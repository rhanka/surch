//! Builds a large forward map (`_id` → document, one FST) on several threads.
//!
//! A commit writes one map whatever the number of tiers the folds left, and an
//! FST is built from its keys in order: on one thread, tens of millions of
//! `_id`s would take most of the commit. Here the key space is cut in parts,
//! each made of all the keys under one prefix; every part is built as a map of
//! its own, without the prefix; and the nodes of the prefixes are written on
//! top of them.
//!
//! This works because the nodes of an FST only refer to one another by the
//! distance between them: the nodes of a part mean the same wherever they are
//! copied. The result is an ordinary map of the `fst` crate, in its format 3,
//! checksum included. It is a little larger than one built in one go, as equal
//! suffixes are not shared across parts.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::AtomicBool;

use fst::map::OpBuilder;
use fst::raw::CompiledAddr;
use fst::{Map, MapBuilder, Streamer};
use rayon::prelude::*;

use super::{look_at, CANCEL_EVERY};
use crate::state::RefreshError;

/// Bytes before the first node: the format version and the type of the map.
const HEADER: usize = 16;
/// Bytes after the root: the number of keys, the address of the root, and a
/// checksum.
const FOOTER: usize = 20;
/// The node that accepts the empty key with the value 0 has no bytes.
const EMPTY_FINAL: CompiledAddr = 0;
/// Nodes with more transitions than this hold an index of them.
const INDEXED_TRANSITIONS: usize = 32;

/// Longest prefix to cut at. Keys that share more are built on one thread.
const MAX_PREFIX: usize = 256;

/// Takes the next key and its value.
type Insert<'a> = dyn FnMut(&[u8], u64) -> Result<(), RefreshError> + 'a;

/// Keys in order, with their values, that can be cut by prefix.
pub(super) trait Keys: Sync {
    /// Every key under one prefix.
    type Part: Send + Sync;

    fn all(&self) -> Self::Part;

    /// The value of the key that `part` has at its prefix, of `depth` bytes,
    /// and the other keys by their next byte.
    fn split(&self, part: &Self::Part, depth: usize) -> (Option<u64>, Vec<(u8, Self::Part)>);

    /// Give every key of `part`, without `prefix`, to `insert`.
    fn visit(
        &self,
        part: &Self::Part,
        prefix: &[u8],
        insert: &mut Insert<'_>,
    ) -> Result<(), RefreshError>;
}

/// The newest state of each key in several maps, oldest first.
pub(super) struct Newest<'a> {
    pub(super) maps: Vec<&'a Map<Vec<u8>>>,
    /// Value of the keys to leave out.
    pub(super) skipped: Option<u64>,
}

/// Where a map stands after a prefix: its rank, its node, and the sum of the
/// outputs on the way.
type Position = (usize, CompiledAddr, u64);

impl Keys for Newest<'_> {
    type Part = Vec<Position>;

    fn all(&self) -> Self::Part {
        let roots = self.maps.iter().map(|map| map.as_fst().root().addr());
        roots.enumerate().map(|(at, root)| (at, root, 0)).collect()
    }

    fn split(&self, part: &Self::Part, _: usize) -> (Option<u64>, Vec<(u8, Self::Part)>) {
        let mut value = None;
        let mut next: BTreeMap<u8, Self::Part> = BTreeMap::new();
        for &(at, addr, output) in part {
            let node = self.maps[at].as_fst().node(addr);
            if node.is_final() {
                value = Some(output + node.final_output().value());
            }
            for transition in node.transitions() {
                let output = output + transition.out.value();
                let part = next.entry(transition.inp).or_default();
                part.push((at, transition.addr, output));
            }
        }
        let value = value.filter(|_| value != self.skipped);
        (value, next.into_iter().collect())
    }

    fn visit(
        &self,
        part: &Self::Part,
        prefix: &[u8],
        insert: &mut Insert<'_>,
    ) -> Result<(), RefreshError> {
        let end = end_of(prefix);
        let mut union = OpBuilder::new();
        for &(at, ..) in part {
            let mut keys = self.maps[at].range().ge(prefix);
            if let Some(end) = &end {
                keys = keys.lt(end);
            }
            union = union.add(keys);
        }
        let mut union = union.union();
        while let Some((key, states)) = union.next() {
            let newest = states.iter().max_by_key(|state| state.index);
            let value = newest.expect("a key comes from a map").value;
            if Some(value) != self.skipped {
                insert(&key[prefix.len()..], value)?;
            }
        }
        Ok(())
    }
}

/// The first key after those that start with `prefix`. `None` when there is
/// none.
fn end_of(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|&byte| byte < u8::MAX)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

/// Keys in memory, sorted, each once.
pub(super) struct Sorted<'a>(pub(super) &'a [(&'a str, u64)]);

impl Keys for Sorted<'_> {
    type Part = Range<usize>;

    fn all(&self) -> Self::Part {
        0..self.0.len()
    }

    fn split(&self, part: &Self::Part, depth: usize) -> (Option<u64>, Vec<(u8, Self::Part)>) {
        let mut rest = part.clone();
        let value = match self.0[rest.clone()].first() {
            Some(&(key, value)) if key.len() == depth => {
                rest.start += 1;
                Some(value)
            }
            _ => None,
        };
        let mut parts = Vec::new();
        while let Some((key, _)) = self.0[rest.clone()].first() {
            let byte = key.as_bytes()[depth];
            let under = |(key, _): &(&str, u64)| key.as_bytes()[depth] == byte;
            let end = rest.start + self.0[rest.clone()].partition_point(under);
            parts.push((byte, rest.start..end));
            rest.start = end;
        }
        (value, parts)
    }

    fn visit(
        &self,
        part: &Self::Part,
        prefix: &[u8],
        insert: &mut Insert<'_>,
    ) -> Result<(), RefreshError> {
        for (key, value) in &self.0[part.clone()] {
            insert(&key.as_bytes()[prefix.len()..], *value)?;
        }
        Ok(())
    }
}

/// What lies under a prefix. No prefix of a part starts another one, and
/// pieces are in the order of their prefixes.
enum Piece<P> {
    /// The key itself, with its value.
    Key(u64),
    Keys(P),
}

/// The map of `keys`, built in about `parts` parts on the thread pool of the
/// caller. `None` when there is no key.
pub(super) fn build<K: Keys>(
    keys: &K,
    parts: usize,
    cancel: &AtomicBool,
) -> Result<Option<Map<Vec<u8>>>, RefreshError> {
    let pieces = cut(keys, parts);
    let built = pieces
        .par_iter()
        .with_max_len(1)
        .map(|(prefix, piece)| match piece {
            Piece::Key(value) => Ok(Some((&prefix[..], Piece::Key(*value)))),
            Piece::Keys(part) => {
                let map = build_part(keys, part, prefix, cancel)?;
                Ok(map.map(|map| (&prefix[..], Piece::Keys(map))))
            }
        })
        .collect::<Result<Vec<_>, RefreshError>>()?;
    let mut built: Vec<_> = built.into_iter().flatten().collect();
    if let [(prefix, Piece::Keys(_))] = &built[..] {
        if prefix.is_empty() {
            let Some((_, Piece::Keys(map))) = built.pop() else {
                unreachable!("matched above");
            };
            return Ok(Some(map));
        }
    }
    if !built
        .iter()
        .any(|(_, piece)| matches!(piece, Piece::Keys(_)))
    {
        // A handful of keys, that no part is left of.
        let mut map = MapBuilder::memory();
        for (key, piece) in &built {
            if let Piece::Key(value) = piece {
                map.insert(key, *value).map_err(|_| RefreshError::IdMaps)?;
            }
        }
        return match built.is_empty() {
            true => Ok(None),
            false => finish(map).map(Some),
        };
    }
    stitch(built).map(Some)
}

fn cut<K: Keys>(keys: &K, parts: usize) -> Vec<(Vec<u8>, Piece<K::Part>)> {
    let mut pieces = vec![(Vec::new(), Piece::Keys(keys.all()))];
    let mut count = 1;
    for depth in 0..MAX_PREFIX {
        if count >= parts || count == 0 {
            break;
        }
        let mut deeper = Vec::with_capacity(pieces.len());
        for (prefix, piece) in pieces {
            let part = match piece {
                Piece::Keys(part) if prefix.len() == depth && count < parts => part,
                piece => {
                    deeper.push((prefix, piece));
                    continue;
                }
            };
            let (value, next) = keys.split(&part, depth);
            count = count - 1 + next.len();
            if let Some(value) = value {
                deeper.push((prefix.clone(), Piece::Key(value)));
            }
            for (byte, part) in next {
                let mut longer = Vec::with_capacity(depth + 1);
                longer.extend_from_slice(&prefix);
                longer.push(byte);
                deeper.push((longer, Piece::Keys(part)));
            }
        }
        pieces = deeper;
    }
    pieces
}

fn build_part<K: Keys>(
    keys: &K,
    part: &K::Part,
    prefix: &[u8],
    cancel: &AtomicBool,
) -> Result<Option<Map<Vec<u8>>>, RefreshError> {
    look_at(cancel)?;
    let mut map = MapBuilder::memory();
    let mut seen = 0usize;
    keys.visit(part, prefix, &mut |key, value| {
        seen += 1;
        if seen.is_multiple_of(CANCEL_EVERY) {
            look_at(cancel)?;
        }
        map.insert(key, value).map_err(|_| RefreshError::IdMaps)
    })?;
    match seen {
        0 => Ok(None),
        _ => finish(map).map(Some),
    }
}

fn finish(map: MapBuilder<Vec<u8>>) -> Result<Map<Vec<u8>>, RefreshError> {
    let bytes = map.into_inner().map_err(|_| RefreshError::IdMaps)?;
    Map::new(bytes).map_err(|_| RefreshError::IdMaps)
}

type BuiltPiece = Piece<Map<Vec<u8>>>;

/// Copy the parts one after the other, then write the nodes that lead to them.
fn stitch(pieces: Vec<(&[u8], BuiltPiece)>) -> Result<Map<Vec<u8>>, RefreshError> {
    let size = |piece: &BuiltPiece| match piece {
        Piece::Key(_) => 0,
        Piece::Keys(map) => map.as_fst().as_bytes().len(),
    };
    let total: usize = pieces.iter().map(|(_, piece)| size(piece)).sum();
    let mut out = Vec::with_capacity(total + 64 * pieces.len() + HEADER + FOOTER);
    let mut keys = 0;
    let mut targets = Vec::with_capacity(pieces.len());
    for (prefix, piece) in pieces {
        let target = match piece {
            Piece::Key(value) => {
                keys += 1;
                Target::Value(value)
            }
            Piece::Keys(map) => {
                keys += map.len();
                let root = map.as_fst().root().addr();
                let bytes = map.as_fst().as_bytes();
                if out.is_empty() {
                    out.extend_from_slice(&bytes[..HEADER]);
                }
                let moved = out.len() - HEADER;
                out.extend_from_slice(&bytes[HEADER..bytes.len() - FOOTER]);
                Target::Node(match root {
                    EMPTY_FINAL => EMPTY_FINAL,
                    root => root + moved,
                })
            }
        };
        targets.push((prefix, target));
    }
    let root = write_nodes(&mut out, &targets, 0);
    out.extend_from_slice(&(keys as u64).to_le_bytes());
    out.extend_from_slice(&(root as u64).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    seal_checksum(out)
}

/// The crate computes the checksum of a map to compare it: ask it for the
/// right one.
fn seal_checksum(mut bytes: Vec<u8>) -> Result<Map<Vec<u8>>, RefreshError> {
    let at = bytes.len() - 4;
    let map = Map::new(&bytes[..]).map_err(|_| RefreshError::IdMaps)?;
    let checksum = match map.as_fst().verify() {
        Ok(()) => 0u32,
        Err(fst::Error::Fst(fst::raw::Error::ChecksumMismatch { got, .. })) => got,
        Err(_) => return Err(RefreshError::IdMaps),
    };
    bytes[at..].copy_from_slice(&checksum.to_le_bytes());
    Map::new(bytes).map_err(|_| RefreshError::IdMaps)
}

/// Where a prefix leads.
enum Target {
    /// The key ends there.
    Value(u64),
    Node(CompiledAddr),
}

/// Write the nodes from the prefix of `depth` bytes that `targets` share to
/// each of them, deepest first. Returns the address of the first one.
fn write_nodes(out: &mut Vec<u8>, targets: &[(&[u8], Target)], depth: usize) -> CompiledAddr {
    let mut value = None;
    let mut rest = targets;
    if let Some(((prefix, target), others)) = targets.split_first() {
        if prefix.len() == depth {
            match target {
                Target::Node(addr) => return *addr,
                Target::Value(end) => value = Some(*end),
            }
            rest = others;
        }
    }
    let next = rest.chunk_by(|(left, _), (right, _)| left[depth] == right[depth]);
    let next = next
        .map(|targets| {
            let byte = targets[0].0[depth];
            (byte, write_nodes(out, targets, depth + 1))
        })
        .collect::<Vec<_>>();
    write_node(out, value, &next)
}

/// Write a node: `value` when a key ends there, and its transitions by byte,
/// ascending, without an output. This is the general form of a node in the
/// format of the crate (`StateAnyTrans`), read backwards from its last byte.
fn write_node(out: &mut Vec<u8>, value: Option<u64>, next: &[(u8, CompiledAddr)]) -> CompiledAddr {
    if next.is_empty() && value == Some(0) {
        return EMPTY_FINAL;
    }
    let start = out.len();
    let distance = |target: CompiledAddr| match target {
        EMPTY_FINAL => 0,
        target => (start - target) as u64,
    };
    let value_size = match value {
        None | Some(0) => 0,
        Some(value) => packed_size(value),
    };
    if value_size > 0 {
        let transitions = std::iter::repeat_n(0, next.len());
        for output in value.into_iter().chain(transitions) {
            out.extend_from_slice(&output.to_le_bytes()[..value_size]);
        }
    }
    let sizes = next
        .iter()
        .map(|&(_, target)| packed_size(distance(target)));
    let distance_size = sizes.max().unwrap_or(0);
    for &(_, target) in next.iter().rev() {
        out.extend_from_slice(&distance(target).to_le_bytes()[..distance_size]);
    }
    out.extend(next.iter().rev().map(|&(byte, _)| byte));
    if next.len() > INDEXED_TRANSITIONS {
        let mut index = [u8::MAX; 256];
        for (at, &(byte, _)) in next.iter().enumerate() {
            index[usize::from(byte)] = at as u8;
        }
        out.extend_from_slice(&index);
    }
    out.push((distance_size as u8) << 4 | value_size as u8);
    let mut state = u8::from(value.is_some()) << 6;
    match next.len() {
        count @ 1..=63 => state |= count as u8,
        // One transition is always counted in the state itself.
        256 => out.push(1),
        count => out.push(count as u8),
    }
    out.push(state);
    out.len() - 1
}

/// Bytes `value` takes, at least one.
fn packed_size(value: u64) -> usize {
    (u64::BITS - value.leading_zeros()).div_ceil(8).max(1) as usize
}

#[cfg(test)]
#[path = "state_tier_build_tests.rs"]
mod tests;
