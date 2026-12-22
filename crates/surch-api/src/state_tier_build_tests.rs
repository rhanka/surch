use super::*;

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % end
    }
}

const DELETED: u64 = u64::MAX;

fn map_of(entries: &BTreeMap<String, u64>) -> Map<Vec<u8>> {
    let mut map = MapBuilder::memory();
    for (key, value) in entries {
        map.insert(key, *value).unwrap();
    }
    finish(map).unwrap()
}

/// `map` holds exactly `expected`, and is a valid map of the crate.
fn assert_map(map: Option<&Map<Vec<u8>>>, expected: &BTreeMap<String, u64>, context: &str) {
    let Some(map) = map else {
        assert!(expected.is_empty(), "{context}: no map");
        return;
    };
    map.as_fst().verify().expect("checksum");
    assert_eq!(map.len(), expected.len(), "{context}");
    let read = map.stream().into_str_vec().unwrap();
    let expected_entries: Vec<_> = expected.iter().map(|(k, v)| (k.clone(), *v)).collect();
    assert!(read == expected_entries, "{context}: streamed entries");
    for (key, value) in expected {
        assert_eq!(map.get(key), Some(*value), "{context}: {key:?}");
        let half = key.chars().count() / 2;
        for near in [format!("{key}!"), key.chars().take(half).collect()] {
            assert_eq!(map.get(&near), expected.get(&near).copied(), "{context}");
        }
    }
    // Ranges walk the nodes in another way.
    if let Some(middle) = expected.keys().nth(expected.len() / 2) {
        let read = fst::IntoStreamer::into_stream(map.range().ge(middle))
            .into_str_vec()
            .unwrap();
        assert_eq!(read.len(), expected.range(middle.clone()..).count());
    }
}

/// Families of `_id`s: sequential, random, nested in one another, wide.
fn id(rng: &mut Rng, family: usize) -> String {
    match family {
        0 => format!("syn-{:09}", rng.below(5_000)),
        1 => format!("{:016x}", rng.below(u64::MAX)),
        2 => "ab".repeat(rng.below(40) as usize),
        3 => char::from_u32(rng.below(0xd7ff) as u32)
            .unwrap()
            .to_string(),
        4 => format!("{}{}", "long-common-prefix/".repeat(16), rng.below(3_000)),
        _ => {
            let family = rng.below(5) as usize;
            id(rng, family)
        }
    }
}

#[test]
fn a_map_built_in_parts_is_the_map_built_in_one_go() {
    let never = AtomicBool::new(false);
    let mut rng = Rng(0x5eed_0001);
    for family in 0..6 {
        for (count, parts) in [(1, 8), (40, 2), (3_000, 1), (3_000, 7), (3_000, 300)] {
            let context = format!("family {family}, {count} ids, {parts} parts");
            let entries: BTreeMap<String, u64> = (0..count)
                .map(|n| (id(&mut rng, family), rng.below(3) * n))
                .collect();
            let sorted: Vec<_> = entries.iter().map(|(k, v)| (k.as_str(), *v)).collect();
            let built = build(&Sorted(&sorted), parts, &never).unwrap();
            assert_map(built.as_ref(), &entries, &context);

            let map = map_of(&entries);
            let one = Newest {
                maps: vec![&map],
                skipped: None,
            };
            assert_map(
                build(&one, parts, &never).unwrap().as_ref(),
                &entries,
                &context,
            );
        }
    }
}

#[test]
fn the_newest_state_of_each_id_wins_in_every_part() {
    let never = AtomicBool::new(false);
    let mut rng = Rng(0x5eed_0002);
    for family in 0..6 {
        for parts in [1, 5, 64, 1_000] {
            let mut states = BTreeMap::new();
            let mut maps = Vec::new();
            for age in 0..5u64 {
                let mut tier = BTreeMap::new();
                for n in 0..800 {
                    let value = match rng.below(4) {
                        0 => DELETED,
                        _ => age * 1_000 + n,
                    };
                    tier.insert(id(&mut rng, family), value);
                }
                states.extend(tier.clone());
                maps.push(map_of(&tier));
            }
            let maps: Vec<_> = maps.iter().collect();
            for skipped in [None, Some(DELETED)] {
                let expected = states
                    .iter()
                    .filter(|&(_, &value)| Some(value) != skipped)
                    .map(|(key, value)| (key.clone(), *value))
                    .collect();
                let maps = maps.clone();
                let built = build(&Newest { maps, skipped }, parts, &never).unwrap();
                let context = format!("family {family}, {parts} parts, skipped {skipped:?}");
                assert_map(built.as_ref(), &expected, &context);
            }
        }
    }
}

/// Every number of transitions a node may have, with and without a value.
#[test]
fn nodes_of_every_width_are_readable() {
    let never = AtomicBool::new(false);
    for width in [1usize, 2, 31, 32, 33, 62, 63, 64, 65, 255, 256] {
        for value in [None, Some(0), Some(7), Some(DELETED)] {
            let leaf = |byte: usize| {
                let mut map = MapBuilder::memory();
                map.insert("", byte as u64 % 3).unwrap();
                map.insert("x", 70_000 + byte as u64).unwrap();
                finish(map).unwrap()
            };
            let bytes: Vec<[u8; 1]> = (0..width).map(|byte| [byte as u8]).collect();
            let mut pieces: Vec<(&[u8], _)> = Vec::new();
            pieces.extend(value.map(|value| (&b""[..], Piece::Key(value))));
            for (at, byte) in bytes.iter().enumerate() {
                pieces.push((byte, Piece::Keys(leaf(at))));
            }
            let map = stitch(pieces).unwrap();
            map.as_fst().verify().unwrap();
            assert_eq!(map.len(), 2 * width + usize::from(value.is_some()));
            assert_eq!(map.get(""), value);
            for byte in 0..256usize {
                let within = byte < width;
                let key = [byte as u8, b'x'];
                assert_eq!(map.get(&key[..1]), within.then_some(byte as u64 % 3));
                assert_eq!(map.get(key), within.then_some(70_000 + byte as u64));
            }
            let mut keys = 0;
            let mut stream = map.stream();
            while stream.next().is_some() {
                keys += 1;
            }
            assert_eq!(keys, map.len());
        }
    }
    let nothing = build(&Sorted(&[]), 8, &never).unwrap();
    assert!(nothing.is_none());
}
