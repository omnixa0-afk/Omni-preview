//! In which order a stream sends a file's chunks (docs/decisions/media-messages.md §7). From the start
//! to the end, unless the receiver plays the file meanwhile and says where: then from there on, and
//! what was passed over last. Pure bookkeeping — the sending is `send_attachment_over_sink`.
//!
//! A block's first chunk always goes before any other of it: it carries the block's proof, and a chunk
//! is sealed under its index alone, so the same chunk must be the same plaintext every time.

use omni_crypto::{CONTENT_TREE_BLOCK_LEAVES, CONTENT_TREE_LEAF_BYTES};
use std::ops::Range;

pub(crate) struct SendOrder {
    /// Leaves of the range this stream sends.
    range: Range<u64>,
    /// By block, from the range's first: sent whole, or not to be sent.
    done: Vec<bool>,
    /// Leaves sent of blocks begun and not done, a bit each.
    begun: std::collections::BTreeMap<u64, u32>,
    /// The next leaf to look at.
    cursor: u64,
    /// The place last asked for.
    asked: Option<u64>,
}

fn leaves_of(file_size: u64) -> u64 {
    file_size.div_ceil(CONTENT_TREE_LEAF_BYTES)
}

impl SendOrder {
    /// The blocks `blocks` of a file of `file_size` bytes, without those `skip` names.
    pub(crate) fn new(file_size: u64, blocks: Range<u64>, skip: impl Fn(u64) -> bool) -> Self {
        let first = blocks.start * CONTENT_TREE_BLOCK_LEAVES;
        let end = (blocks.end * CONTENT_TREE_BLOCK_LEAVES).min(leaves_of(file_size));
        Self {
            range: first..end.max(first),
            done: blocks.map(skip).collect(),
            begun: std::collections::BTreeMap::new(),
            cursor: first,
            asked: None,
        }
    }

    /// The next leaf to send, `None` when all are. `play_from`: the byte the receiver plays from now.
    pub(crate) fn next(&mut self, play_from: Option<u64>) -> Option<u64> {
        if play_from != self.asked {
            self.asked = play_from;
            if let Some(leaf) = play_from.map(|byte| byte / CONTENT_TREE_LEAF_BYTES).filter(|leaf| self.range.contains(leaf)) {
                self.cursor = leaf;
            }
        }
        let leaf = match self.unsent_from(self.cursor) {
            Some(leaf) => leaf,
            None => self.unsent_from(self.range.start)?,
        };
        let block = leaf / CONTENT_TREE_BLOCK_LEAVES;
        let first = block * CONTENT_TREE_BLOCK_LEAVES;
        // The proof first; the place asked for right after it.
        let send = if self.begun.contains_key(&block) { leaf } else { first };
        self.cursor = if send == leaf { leaf + 1 } else { leaf };
        let sent = self.begun.entry(block).or_insert(0);
        *sent |= 1 << (send - first);
        let in_block = (self.range.end - first).min(CONTENT_TREE_BLOCK_LEAVES);
        if u64::from(sent.count_ones()) == in_block {
            self.begun.remove(&block);
            let at = self.at(block);
            self.done[at] = true;
        }
        Some(send)
    }

    fn at(&self, block: u64) -> usize {
        (block - self.range.start / CONTENT_TREE_BLOCK_LEAVES) as usize
    }

    fn unsent_from(&self, from: u64) -> Option<u64> {
        let mut leaf = from;
        while leaf < self.range.end {
            let block = leaf / CONTENT_TREE_BLOCK_LEAVES;
            if self.done[self.at(block)] {
                leaf = (block + 1) * CONTENT_TREE_BLOCK_LEAVES;
                continue;
            }
            let sent = self.begun.get(&block).is_some_and(|sent| sent & (1 << (leaf % CONTENT_TREE_BLOCK_LEAVES)) != 0);
            if !sent {
                return Some(leaf);
            }
            leaf += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAF: u64 = CONTENT_TREE_LEAF_BYTES;
    const BLOCK: u64 = CONTENT_TREE_BLOCK_LEAVES;

    fn rest(order: &mut SendOrder, play_from: Option<u64>) -> Vec<u64> {
        std::iter::from_fn(|| order.next(play_from)).collect()
    }

    #[test]
    fn a_file_goes_from_its_start_to_its_end() {
        let size = (2 * BLOCK + 3) * LEAF - 5;
        assert_eq!(rest(&mut SendOrder::new(size, 0..3, |_| false), None), (0..2 * BLOCK + 3).collect::<Vec<_>>());
        assert_eq!(rest(&mut SendOrder::new(size, 1..3, |block| block == 1), None), (2 * BLOCK..2 * BLOCK + 3).collect::<Vec<_>>());
        assert!(rest(&mut SendOrder::new(0, 0..0, |_| false), None).is_empty());
    }

    /// An MP4 whose table is at its end, then a jump: the proof, the place asked for, the rest last,
    /// and every leaf once.
    #[test]
    fn the_place_played_from_goes_first_and_every_leaf_once() {
        let mut order = SendOrder::new(3 * BLOCK * LEAF, 0..3, |_| false);
        let mut sent = vec![order.next(None).unwrap(), order.next(None).unwrap()];
        let tail = 3 * BLOCK - 1;
        sent.extend([order.next(Some(tail * LEAF + 7)).unwrap(), order.next(Some(tail * LEAF + 7)).unwrap()]);
        assert_eq!(sent, [0, 1, 2 * BLOCK, tail]);
        // Back at the start: its block is begun, so its proof is there.
        assert_eq!(order.next(Some(2 * LEAF)), Some(2));
        sent.push(2);
        // The same word again does not turn it back.
        sent.extend(rest(&mut order, Some(2 * LEAF)));
        assert_eq!(sent[5], 3);
        sent.sort_unstable();
        assert_eq!(sent, (0..3 * BLOCK).collect::<Vec<_>>());
    }

    #[test]
    fn a_place_outside_the_range_changes_nothing() {
        let mut order = SendOrder::new(3 * BLOCK * LEAF, 1..2, |_| false);
        assert_eq!(order.next(Some(0)), Some(BLOCK));
        assert_eq!(order.next(Some(u64::MAX)), Some(BLOCK + 1));
    }
}
