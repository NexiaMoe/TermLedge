//! RFC 6143 CutText and the RFB extended clipboard text format.
//! The network task can only offer text explicitly sent by the user.
use anyhow::{Result, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use std::io::{Read, Write};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use zeroize::Zeroizing;

const LIMIT: usize = 1024 * 1024;
const TEXT: u32 = 1;
const CAPS: u32 = 1 << 24;
const REQUEST: u32 = 1 << 25;
const PEEK: u32 = 1 << 26;
const NOTIFY: u32 = 1 << 27;
const PROVIDE: u32 = 1 << 28;
const TOO_LARGE: &str = "Clipboard exceeds 1 MiB";
const INVALID: &str = "Invalid remote clipboard text";

type Bytes = Zeroizing<Vec<u8>>;
pub type RemoteText = Result<Zeroizing<String>, &'static str>;

#[derive(Default, Copy, Clone)]
pub struct Capabilities {
    extended: bool,
    unsolicited: usize,
}

pub struct Clipboard {
    pub remote: watch::Receiver<Option<RemoteText>>,
    caps: watch::Receiver<Capabilities>,
}

pub struct Peer {
    remote: watch::Sender<Option<RemoteText>>,
    caps: watch::Sender<Capabilities>,
    offered: Option<Bytes>,
}

pub fn channel() -> (Clipboard, Peer) {
    let (remote, rx) = watch::channel(None);
    let (caps, capabilities) = watch::channel(Capabilities::default());
    (
        Clipboard {
            remote: rx,
            caps: capabilities,
        },
        Peer {
            remote,
            caps,
            offered: None,
        },
    )
}

pub struct Paste {
    text: Bytes,
    extended: bool,
}

impl Clipboard {
    pub fn prepare(&self, text: &str) -> Result<Paste, &'static str> {
        if text.is_empty() || text.contains('\0') {
            return Err("No plain text to send");
        }
        if text.len() > LIMIT {
            return Err(TOO_LARGE);
        }
        let normalized = Zeroizing::new(text.replace("\r\n", "\n").replace('\r', "\n"));
        let extended = self.caps.borrow().extended;
        let mut bytes = Zeroizing::new(Vec::new());
        if extended {
            for b in normalized.bytes() {
                if b == b'\n' {
                    bytes.push(b'\r');
                }
                bytes.push(b);
            }
            bytes.push(0);
        } else {
            for c in normalized.chars() {
                bytes.push(
                    u8::try_from(c as u32)
                        .map_err(|_| "This VNC server only accepts Latin-1 text")?,
                );
            }
        }
        if bytes.len() > LIMIT {
            return Err(TOO_LARGE);
        }
        Ok(Paste {
            text: bytes,
            extended,
        })
    }
}

async fn send(w: &mut (impl AsyncWrite + Unpin), flags: u32, bytes: &[u8]) -> Result<()> {
    w.write_all(&[6, 0, 0, 0]).await?;
    if flags == 0 {
        w.write_u32(bytes.len() as u32).await?;
    } else {
        w.write_i32(-4 - bytes.len() as i32).await?;
        w.write_u32(flags).await?;
    }
    w.write_all(bytes).await?;
    Ok(())
}

async fn provide(w: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&(bytes.len() as u32).to_be_bytes())?;
    encoder.write_all(bytes)?;
    let data = Zeroizing::new(encoder.finish()?);
    send(w, PROVIDE | TEXT, &data).await
}

fn decode(data: &[u8]) -> RemoteText {
    let mut decoder = ZlibDecoder::new(data);
    let mut size = [0; 4];
    decoder.read_exact(&mut size).map_err(|_| INVALID)?;
    let n = u32::from_be_bytes(size) as usize;
    if n > LIMIT {
        return Err(TOO_LARGE);
    }
    let mut bytes = Zeroizing::new(vec![0; n]);
    decoder.read_exact(&mut bytes).map_err(|_| INVALID)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| INVALID)?
        .trim_end_matches('\0');
    if text.contains('\0') {
        return Err(INVALID);
    }
    Ok(Zeroizing::new(text.replace("\r\n", "\n")))
}

pub struct Message {
    flags: u32,
    data: Bytes,
}

pub async fn receive(reader: &mut (impl AsyncRead + Unpin)) -> Result<Message> {
    let mut pad = [0; 3];
    reader.read_exact(&mut pad).await?;
    let length = reader.read_i32().await?;
    let n = length.unsigned_abs() as usize;
    ensure!(n <= 4 * LIMIT, "VNC clipboard message too large");
    let (flags, size) = if length < 0 {
        ensure!(n >= 4, "Invalid VNC clipboard message");
        (reader.read_u32().await?, n - 4)
    } else {
        (0, n)
    };
    let mut data = Zeroizing::new(vec![0; size]);
    reader.read_exact(&mut data).await?;
    Ok(Message { flags, data })
}

impl Peer {
    pub async fn paste(&mut self, w: &mut (impl AsyncWrite + Unpin), paste: Paste) -> Result<()> {
        self.offered = None;
        if !paste.extended {
            return send(w, 0, &paste.text).await;
        }
        if paste.text.len() <= self.caps.borrow().unsolicited {
            provide(w, &paste.text).await?;
        } else {
            send(w, NOTIFY | TEXT, &[]).await?;
        }
        self.offered = Some(paste.text);
        Ok(())
    }

    pub async fn handle(&mut self, w: &mut (impl AsyncWrite + Unpin), msg: Message) -> Result<()> {
        let Message { flags, data } = msg;
        if flags == 0 {
            self.offered = None;
            let text = if data.len() > LIMIT {
                Err(TOO_LARGE)
            } else if data.contains(&0) {
                Err(INVALID)
            } else {
                Ok(Zeroizing::new(
                    data.iter().copied().map(char::from).collect(),
                ))
            };
            self.remote.send_replace(Some(text));
        } else if flags & CAPS != 0 {
            let has = |flag| flags & flag != 0;
            let extended = has(TEXT) && has(NOTIFY) && has(PROVIDE) && data.len() >= 4;
            let unsolicited = if extended {
                u32::from_be_bytes(data[..4].try_into()?) as usize
            } else {
                0
            };
            self.caps.send_replace(Capabilities {
                extended,
                unsolicited,
            });
            send(
                w,
                CAPS | TEXT | REQUEST | PEEK | NOTIFY | PROVIDE,
                &0u32.to_be_bytes(),
            )
            .await?;
        } else {
            match flags & 0xff00_0000 {
                NOTIFY => {
                    self.offered = None;
                    self.remote.send_replace(None);
                    if flags & TEXT != 0 {
                        send(w, REQUEST | TEXT, &[]).await?;
                    }
                }
                PROVIDE if flags & TEXT != 0 => {
                    self.offered = None;
                    self.remote.send_replace(Some(decode(&data)));
                }
                REQUEST if flags & TEXT != 0 => {
                    if let Some(bytes) = &self.offered {
                        provide(w, bytes).await?;
                    }
                }
                PEEK => send(w, NOTIFY | u32::from(self.offered.is_some()), &[]).await?,
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parse(bytes: &[u8]) -> Message {
        assert_eq!(bytes[0], 6);
        let mut payload = &bytes[1..];
        let result = receive(&mut payload).await.unwrap();
        assert!(payload.is_empty());
        result
    }

    #[tokio::test]
    async fn extended_clipboard_only_serves_explicit_pastes_and_handles_unicode() {
        let (ui, mut peer) = channel();
        let mut out = Vec::new();
        let request = || Message {
            flags: REQUEST | TEXT,
            data: Bytes::default(),
        };
        peer.handle(&mut out, request()).await.unwrap();
        assert!(out.is_empty());
        peer.handle(
            &mut out,
            Message {
                flags: CAPS | TEXT | NOTIFY | REQUEST | PROVIDE,
                data: Zeroizing::new(vec![0; 4]),
            },
        )
        .await
        .unwrap();
        assert_ne!(parse(&out).await.flags & CAPS, 0);
        out.clear();
        let text = "你好, café 👋\nSecond line";
        peer.paste(&mut out, ui.prepare(text).unwrap())
            .await
            .unwrap();
        assert_eq!(parse(&out).await.flags, NOTIFY | TEXT);
        out.clear();
        peer.handle(&mut out, request()).await.unwrap();
        let reply = parse(&out).await;
        assert_eq!(reply.flags, PROVIDE | TEXT);
        out.clear();
        peer.handle(
            &mut out,
            Message {
                flags: NOTIFY | TEXT,
                data: Bytes::default(),
            },
        )
        .await
        .unwrap();
        assert_eq!(parse(&out).await.flags, REQUEST | TEXT);
        out.clear();
        peer.handle(&mut out, reply).await.unwrap();
        assert_eq!(
            ui.remote
                .borrow()
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .as_str(),
            text
        );
        peer.handle(&mut out, request()).await.unwrap();
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn malformed_and_oversized_text_is_not_pasted() {
        let (ui, _) = channel();
        assert!(ui.prepare("🙂").is_err());
        assert!(ui.prepare("a\0b").is_err());
        assert!(ui.prepare(&"a".repeat(LIMIT + 1)).is_err());
        assert!(decode(b"bad zlib").is_err());
        let mut compressed = ZlibEncoder::new(Vec::new(), Compression::fast());
        compressed.write_all(&u32::MAX.to_be_bytes()).unwrap();
        assert_eq!(
            decode(&compressed.finish().unwrap()).unwrap_err(),
            TOO_LARGE
        );
        assert!(
            receive(&mut [0, 0, 0, 0x80, 0, 0, 0].as_slice())
                .await
                .is_err()
        );
    }
}
