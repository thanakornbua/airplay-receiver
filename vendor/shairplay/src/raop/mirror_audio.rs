//! Screen-mirroring audio (stream type 96, `ct` 8): AAC-ELD over RTP/UDP.
//!
//! Local addition for airplay-receiver. Packets are AES-128-CBC encrypted with the
//! session key; the IV restarts for every packet and a trailing partial block is
//! sent in the clear. Frames are decrypted, put back in order and handed to the
//! application still encoded.

use std::sync::Arc;

use aes::cipher::{BlockModeDecrypt, KeyIvInit};
use tokio::net::UdpSocket;

use crate::raop::{AudioCodec, AudioFormat, AudioHandler};

const RTP_HEADER_LEN: usize = 12;
/// Sent by iOS in place of a frame while there is no sound.
const NO_DATA_MARKER: [u8; 4] = [0x00, 0x68, 0x34, 0x00];
const WINDOW: usize = 32;
/// Packets waiting behind a gap before the missing one is given up (about 90 ms).
const MAX_WAITING: usize = 8;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// Aborts the receive task when the RTSP connection lets go of it.
pub(crate) struct AbortOnDrop(pub(crate) tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn decrypt(key: &[u8; 16], iv: &[u8; 16], payload: &mut [u8]) {
    let full = payload.len() / 16 * 16;
    if full > 0 {
        let _ = Aes128CbcDec::new(key.into(), iv.into())
            .decrypt_padded::<aes::cipher::block_padding::NoPadding>(&mut payload[..full]);
    }
}

/// Small reorder buffer keyed by RTP sequence number.
struct Reorder {
    next: Option<u16>,
    waiting: usize,
    slots: [Option<Vec<u8>>; WINDOW],
}

impl Reorder {
    fn new() -> Self {
        Self {
            next: None,
            waiting: 0,
            slots: std::array::from_fn(|_| None),
        }
    }

    fn push(&mut self, seq: u16, frame: Vec<u8>, mut deliver: impl FnMut(&[u8])) {
        let next = *self.next.get_or_insert(seq);
        let ahead = seq.wrapping_sub(next) as i16;
        if (-(WINDOW as i16)..0).contains(&ahead) {
            return; // late or duplicate
        }
        if ahead < 0 || ahead as usize >= WINDOW {
            // The sender restarted its numbering: start again from here.
            self.slots.fill_with(|| None);
            self.waiting = 0;
            self.next = Some(seq);
        }
        let slot = &mut self.slots[seq as usize % WINDOW];
        if slot.is_none() {
            *slot = Some(frame);
            self.waiting += 1;
        }
        self.drain(&mut deliver);
        while self.waiting >= MAX_WAITING {
            self.next = self.next.map(|n| n.wrapping_add(1));
            self.drain(&mut deliver);
        }
    }

    fn drain(&mut self, deliver: &mut impl FnMut(&[u8])) {
        while let Some(n) = self.next
            && let Some(frame) = self.slots[n as usize % WINDOW].take()
        {
            self.waiting -= 1;
            self.next = Some(n.wrapping_add(1));
            deliver(&frame);
        }
    }
}

/// Receive mirroring audio until the task is aborted.
pub(crate) async fn run(
    data: UdpSocket,
    control: UdpSocket,
    key: [u8; 16],
    iv: [u8; 16],
    sample_rate: u32,
    handler: Arc<dyn AudioHandler>,
) {
    let mut session = handler.audio_init(AudioFormat {
        codec: AudioCodec::AacEld,
        bits: 32,
        channels: 2,
        sample_rate,
    });
    let mut reorder = Reorder::new();
    let mut buf = vec![0u8; 4096];
    let mut control_buf = [0u8; 512];
    loop {
        tokio::select! {
            result = data.recv_from(&mut buf) => {
                let Ok((len, _)) = result else { continue };
                if len <= RTP_HEADER_LEN || buf[RTP_HEADER_LEN..len] == NO_DATA_MARKER {
                    continue;
                }
                let seq = u16::from_be_bytes([buf[2], buf[3]]);
                let mut frame = buf[RTP_HEADER_LEN..len].to_vec();
                decrypt(&key, &iv, &mut frame);
                reorder.push(seq, frame, |f| session.audio_encoded(f));
            }
            // Sync packets; kept drained so the port stays open for the sender.
            _ = control.recv_from(&mut control_buf) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockModeEncrypt;

    fn collect(seqs: &[u16]) -> Vec<u8> {
        let mut r = Reorder::new();
        let mut out = Vec::new();
        for &s in seqs {
            r.push(s, vec![s as u8], |f| out.push(f[0]));
        }
        out
    }

    #[test]
    fn puts_frames_back_in_order_and_drops_duplicates() {
        assert_eq!(collect(&[1, 3, 2, 2, 4]), [1, 2, 3, 4]);
    }

    #[test]
    fn survives_sequence_wraparound() {
        assert_eq!(collect(&[65534, 65535, 1, 0]), [254, 255, 0, 1]);
    }

    #[test]
    fn gives_up_on_a_lost_packet() {
        let out = collect(&[1, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(out, [1, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
    }

    #[test]
    fn restarts_after_a_jump() {
        assert_eq!(collect(&[1, 2, 5000, 5001]), [1, 2, 136, 137]);
    }

    #[test]
    fn leaves_the_partial_block_in_clear() {
        let (key, iv) = ([7u8; 16], [9u8; 16]);
        let plain: Vec<u8> = (0..37).collect();
        let mut data = plain.clone();
        cbc::Encryptor::<aes::Aes128>::new((&key).into(), (&iv).into())
            .encrypt_padded::<aes::cipher::block_padding::NoPadding>(&mut data[..32], 32)
            .unwrap();
        assert_ne!(data, plain);
        decrypt(&key, &iv, &mut data);
        assert_eq!(data, plain);
    }
}
