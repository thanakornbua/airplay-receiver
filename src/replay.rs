//! `--replay file.h264` plays a recorded stream through the same path a mirrored
//! screen takes, for checks without an iPhone. The file is Annex B H.264 with an
//! access unit delimiter before every frame.

use std::time::{Duration, Instant};

use shairplay::{PacketKind, VideoPacket};

use crate::stage::Stage;
use crate::state::Event;

fn units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> =
        data.windows(3).enumerate().filter(|(_, w)| *w == [0, 0, 1]).map(|(i, _)| i + 3).collect();
    starts.push(data.len() + 3);
    starts
        .windows(2)
        .map(|p| {
            let mut end = (p[1] - 3).min(data.len());
            while end > p[0] && data[end - 1] == 0 {
                end -= 1;
            }
            &data[p[0]..end]
        })
        .collect()
}

pub fn start(file: &str, stage: Stage) -> std::io::Result<()> {
    let data = std::fs::read(file)?;
    let (mut sps, mut pps, mut frames) = (Vec::new(), Vec::new(), Vec::<Vec<u8>>::new());
    for unit in units(&data) {
        match unit.first().map(|b| b & 0x1f) {
            Some(9) => frames.push(Vec::new()),
            Some(7) => sps = unit.to_vec(),
            Some(8) => pps = unit.to_vec(),
            Some(_) => {
                if let Some(f) = frames.last_mut() {
                    f.extend((unit.len() as u32).to_be_bytes());
                    f.extend(unit);
                }
            }
            None => {}
        }
    }
    let mut record = vec![1, 100, 0, 40, 0xff, 0xe1];
    record.extend((sps.len() as u16).to_be_bytes());
    record.extend(&sps);
    record.push(1);
    record.extend((pps.len() as u16).to_be_bytes());
    record.extend(&pps);
    std::thread::spawn(move || {
        stage.post(Event::Sender("iPhone".into()));
        std::thread::sleep(Duration::from_secs(2));
        let send = |kind, payload: Vec<u8>| {
            stage.packet(1, VideoPacket { kind, timestamp: 0, payload: payload.into() });
        };
        send(PacketKind::AvcC, record);
        let started = Instant::now();
        for (i, f) in frames.into_iter().enumerate() {
            let due = Duration::from_micros(i as u64 * 16_667);
            std::thread::sleep(due.saturating_sub(started.elapsed()));
            send(PacketKind::Payload, f);
        }
        stage.post(Event::MirrorEnded(1));
        std::thread::sleep(Duration::from_secs(3600));
    });
    Ok(())
}
