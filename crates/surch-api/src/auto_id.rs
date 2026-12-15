use std::{
    sync::{LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use uuid::Uuid;

static GENERATOR: LazyLock<Mutex<TimeBasedIdGenerator>> =
    LazyLock::new(|| Mutex::new(TimeBasedIdGenerator::new()));

pub(crate) fn generate() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    GENERATOR
        .lock()
        .expect("document id generator lock should not be poisoned")
        .next(now_ms)
}

struct TimeBasedIdGenerator {
    process_id: [u8; 6],
    sequence: u32,
    timestamp: u64,
}

impl TimeBasedIdGenerator {
    fn new() -> Self {
        let random = Uuid::new_v4().into_bytes();
        // These bytes exclude the UUID version and variant bits. Fresh process
        // entropy distinguishes IDs across nodes and across restarts.
        Self {
            process_id: random[..6].try_into().expect("six random bytes"),
            sequence: u32::from_le_bytes([random[9], random[10], random[11], 0]),
            timestamp: 0,
        }
    }

    fn next(&mut self, now_ms: u64) -> String {
        self.sequence = (self.sequence + 1) & 0x00ff_ffff;
        // Keep the sequence and timestamp together so parallel callers cannot
        // reuse an ID if the system clock moves backward or the sequence wraps.
        self.timestamp = self.timestamp.max(now_ms) + u64::from(self.sequence == 0);

        // Elasticsearch 7 TimeBasedUUIDGenerator lays out a 48-bit timestamp,
        // 48-bit process identifier and 24-bit sequence in 15 bytes.
        let time = self.timestamp.to_le_bytes();
        let seq = self.sequence.to_le_bytes();
        let [p0, p1, p2, p3, p4, p5] = self.process_id;
        URL_SAFE_NO_PAD.encode([
            seq[0], seq[2], time[2], time[3], time[4], time[5], p0, p1, p2, p3, p4, p5, time[1],
            seq[1], time[0],
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_es_byte_order_when_sequence_wraps_and_clock_moves_back() {
        let mut generator = TimeBasedIdGenerator {
            process_id: [6, 7, 8, 9, 10, 11],
            sequence: 0xff_ff_fe,
            timestamp: 0,
        };
        let time = 0x0504_0302_0100;
        assert_eq!(
            URL_SAFE_NO_PAD.decode(generator.next(time)).unwrap(),
            [255, 255, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 1, 255, 0],
        );
        assert_eq!(
            URL_SAFE_NO_PAD.decode(generator.next(time - 100)).unwrap(),
            [0, 0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 1, 0, 1],
        );
    }
}
