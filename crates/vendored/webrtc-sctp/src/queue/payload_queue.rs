use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use portable_atomic::AtomicUsize;

use crate::chunk::chunk_payload_data::ChunkPayloadData;
use crate::chunk::chunk_selective_ack::GapAckBlock;
use crate::util::*;

#[derive(Default, Debug)]
pub(crate) struct PayloadQueue {
    pub(crate) length: Arc<AtomicUsize>,
    pub(crate) chunk_map: HashMap<u32, ChunkPayloadData>,
    pub(crate) sorted: VecDeque<u32>,
    pub(crate) dup_tsn: Vec<u32>,
    pub(crate) n_bytes: usize,
    /// roomler (#5424): the bytes marked to be sent again, and the chunks
    /// acknowledged above a hole.
    n_marked: usize,
    n_acked: usize,
}

impl PayloadQueue {
    pub(crate) fn new(length: Arc<AtomicUsize>) -> Self {
        length.store(0, Ordering::SeqCst);
        PayloadQueue {
            length,
            ..Default::default()
        }
    }

    pub(crate) fn can_push(&self, p: &ChunkPayloadData, cumulative_tsn: u32) -> bool {
        !(self.chunk_map.contains_key(&p.tsn) || sna32lte(p.tsn, cumulative_tsn))
    }

    pub(crate) fn push_no_check(&mut self, p: ChunkPayloadData) {
        let tsn = p.tsn;
        self.n_bytes += p.user_data.len();
        self.chunk_map.insert(tsn, p);
        self.length.fetch_add(1, Ordering::SeqCst);

        if self.sorted.is_empty() || sna32gt(tsn, *self.sorted.back().unwrap()) {
            self.sorted.push_back(tsn);
        } else if sna32lt(tsn, *self.sorted.front().unwrap()) {
            self.sorted.push_front(tsn);
        } else {
            fn compare_tsn(a: u32, b: u32) -> std::cmp::Ordering {
                if sna32lt(a, b) {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            }
            let pos = match self
                .sorted
                .binary_search_by(|element| compare_tsn(*element, tsn))
            {
                Ok(pos) => pos,
                Err(pos) => pos,
            };
            self.sorted.insert(pos, tsn);
        }
    }

    /// push pushes a payload data. If the payload data is already in our queue or
    /// older than our cumulative_tsn marker, it will be recorded as duplications,
    /// which can later be retrieved using popDuplicates.
    pub(crate) fn push(&mut self, p: ChunkPayloadData, cumulative_tsn: u32) -> bool {
        let ok = self.chunk_map.contains_key(&p.tsn);
        if ok || sna32lte(p.tsn, cumulative_tsn) {
            // Found the packet, log in dups
            self.dup_tsn.push(p.tsn);
            return false;
        }

        self.push_no_check(p);
        true
    }

    /// pop pops only if the oldest chunk's TSN matches the given TSN.
    pub(crate) fn pop(&mut self, tsn: u32) -> Option<ChunkPayloadData> {
        if Some(&tsn) == self.sorted.front() {
            self.sorted.pop_front();
            if let Some(c) = self.chunk_map.remove(&tsn) {
                self.length.fetch_sub(1, Ordering::SeqCst);
                self.n_bytes -= c.user_data.len();
                // roomler (#5424)
                self.n_acked -= usize::from(c.acked);
                if c.retransmit {
                    self.n_marked -= c.user_data.len();
                }
                return Some(c);
            }
        }

        None
    }

    /// get returns reference to chunkPayloadData with the given TSN value.
    pub(crate) fn get(&self, tsn: u32) -> Option<&ChunkPayloadData> {
        self.chunk_map.get(&tsn)
    }
    pub(crate) fn get_mut(&mut self, tsn: u32) -> Option<&mut ChunkPayloadData> {
        self.chunk_map.get_mut(&tsn)
    }

    /// popDuplicates returns an array of TSN values that were found duplicate.
    pub(crate) fn pop_duplicates(&mut self) -> Vec<u32> {
        self.dup_tsn.drain(..).collect()
    }

    pub(crate) fn get_gap_ack_blocks(&self, cumulative_tsn: u32) -> Vec<GapAckBlock> {
        if self.chunk_map.is_empty() {
            return vec![];
        }

        let mut b = GapAckBlock::default();
        let mut gap_ack_blocks = vec![];
        for (i, tsn) in self.sorted.iter().enumerate() {
            let diff = if *tsn >= cumulative_tsn {
                (*tsn - cumulative_tsn) as u16
            } else {
                0
            };

            if i == 0 {
                b.start = diff;
                b.end = b.start;
            } else if b.end + 1 == diff {
                b.end += 1;
            } else {
                gap_ack_blocks.push(b);

                b.start = diff;
                b.end = diff;
            }
        }

        gap_ack_blocks.push(b);

        gap_ack_blocks
    }

    pub(crate) fn get_gap_ack_blocks_string(&self, cumulative_tsn: u32) -> String {
        let mut s = format!("cumTSN={cumulative_tsn}");
        for b in self.get_gap_ack_blocks(cumulative_tsn) {
            s += format!(",{}-{}", b.start, b.end).as_str();
        }
        s
    }

    pub(crate) fn mark_as_acked(&mut self, tsn: u32) -> usize {
        let n_bytes_acked = if let Some(c) = self.chunk_map.get_mut(&tsn) {
            let n = c.user_data.len();
            // roomler (#5424)
            self.n_acked += usize::from(!c.acked);
            if c.retransmit {
                self.n_marked -= n;
            }
            c.acked = true;
            c.retransmit = false;
            self.n_bytes -= n;
            c.user_data.clear();
            n
        } else {
            0
        };

        n_bytes_acked
    }

    pub(crate) fn get_last_tsn_received(&self) -> Option<&u32> {
        self.sorted.back()
    }

    pub(crate) fn mark_all_to_retrasmit(&mut self) {
        for c in self.chunk_map.values_mut() {
            if c.acked || c.abandoned() {
                continue;
            }
            // roomler (#5424)
            if !c.retransmit {
                self.n_marked += c.user_data.len();
            }
            c.retransmit = true;
        }
    }

    /// roomler (FR-148 P4b-1, D55): `mark_all_to_retrasmit`, leaving out the
    /// chunks `keep_out` names. A deadline chunk's message may still have
    /// fragments to send, and `abandoned()` holds only once all are out.
    pub(crate) fn mark_all_to_retransmit_except(
        &mut self,
        keep_out: impl Fn(&ChunkPayloadData) -> bool,
    ) {
        for c in self.chunk_map.values_mut() {
            if c.acked || c.abandoned() || keep_out(c) {
                continue;
            }
            // roomler (#5424)
            if !c.retransmit {
                self.n_marked += c.user_data.len();
            }
            c.retransmit = true;
        }
    }

    /// roomler (#5424): marks one chunk still out to be sent again.
    pub(crate) fn mark_to_retransmit(&mut self, tsn: u32) {
        if let Some(c) = self.chunk_map.get_mut(&tsn) {
            if !c.acked && !c.retransmit {
                c.retransmit = true;
                self.n_marked += c.user_data.len();
            }
        }
    }

    /// roomler (#5424): it is sent again now.
    pub(crate) fn unmark_to_retransmit(&mut self, tsn: u32) {
        if let Some(c) = self.chunk_map.get_mut(&tsn) {
            if c.retransmit {
                c.retransmit = false;
                self.n_marked -= c.user_data.len();
            }
        }
    }

    /// roomler (#5424): the bytes marked and not sent again yet.
    pub(crate) fn n_marked_bytes(&self) -> usize {
        self.n_marked
    }

    /// roomler (#5424): the bytes on their way (RFC 6675's pipe): out, and
    /// neither acknowledged, nor waiting to be sent again, nor given up. After
    /// an outage no SACK takes a given-up chunk out before the chunks below it
    /// came, so counted here it could hold those back for good.
    pub(crate) fn n_bytes_on_their_way(&self) -> usize {
        let out = self.chunk_map.values().filter(|c| !c.retransmit);
        // An acknowledged chunk holds no data any more.
        out.filter(|c| !c.abandoned())
            .map(|c| c.user_data.len())
            .sum()
    }

    /// roomler (#5424): the copies sent of the chunks still here, each by its
    /// TSN, and `most` of them at most. It walks the whole queue, about 30 us
    /// for 5 MB, once at a recovery's first cut; `n_bytes_on_their_way` does
    /// that at every send while something is marked.
    pub(crate) fn copies(&self, most: usize) -> Vec<u32> {
        let again = |c: &ChunkPayloadData| {
            std::iter::repeat_n(c.tsn, c.nsent.saturating_sub(1) as usize)
        };
        let copies = self.chunk_map.values().flat_map(again);
        copies.take(most).collect()
    }

    /// roomler (#5424): the chunks acknowledged above a hole.
    pub(crate) fn n_acked(&self) -> usize {
        self.n_acked
    }

    pub(crate) fn get_num_bytes(&self) -> usize {
        self.n_bytes
    }

    pub(crate) fn len(&self) -> usize {
        assert_eq!(self.chunk_map.len(), self.length.load(Ordering::SeqCst));
        self.chunk_map.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
