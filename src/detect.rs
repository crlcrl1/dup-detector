use std::collections::BTreeSet;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use rayon::prelude::*;

use crate::config::Config;
use crate::encode;
use crate::fast_hash::{FastMap, FastSet};
use crate::language::LanguageId;
use crate::model::{CloneGroup, CloneType, Occurrence, SourceFile, SpanMeta, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    file_a: u32,
    file_b: u32,
    start_a: u32,
    start_b: u32,
}

#[inline]
fn pair_key(candidate: &Candidate) -> u64 {
    ((candidate.file_a as u64) << 32) | candidate.file_b as u64
}

fn push_groups<'a>(candidates: &'a [Candidate], groups: &mut Vec<(u64, &'a [Candidate])>) {
    let mut start = 0;
    while start < candidates.len() {
        let key = pair_key(&candidates[start]);
        let mut end = start + 1;
        while end < candidates.len() && pair_key(&candidates[end]) == key {
            end += 1;
        }
        groups.push((key, &candidates[start..end]));
        start = end;
    }
}

type Seed = (u64, u32, u32);

const MAX_REFINED_SPAN: usize = 256;

fn frequent_unit_groups(
    bucket: &[Seed],
    interior: &[Occurrence],
    files: &[&SourceFile],
    config: &Config,
    scratch: &mut ClusterScratch,
) -> Vec<Vec<Occurrence>> {
    let mut units = interior.to_vec();
    for &(_, file, start) in bucket {
        let token = &files[file as usize].tokens[start as usize];
        for end in [token.unit_end_of_start, token.container_end_of_start] {
            if end >= start + config.seed_window as u32 {
                units.push(Occurrence { file, start, end });
            }
        }
    }
    let length = |o: &Occurrence| o.end - o.start;
    units.retain(|occ| meets_min_lines(files[occ.file as usize], occ, config.min_lines));
    units.sort_unstable_by_key(|o| (std::cmp::Reverse(length(o)), *o));
    units.dedup();
    units
        .chunk_by(|a, b| length(a) == length(b))
        .filter(|occs| occs.len() >= config.min_occurrences.max(2))
        .flat_map(|occs| representative_classes(files, occs, config, scratch))
        .map(|(_, group)| group)
        .filter(|group| group.len() >= 2)
        .collect()
}

fn push_pair(candidates: &mut Vec<Candidate>, a: Seed, b: Seed, window: usize) {
    let (_, file_a, start_a) = a;
    let (_, file_b, start_b) = b;
    if file_a == file_b && start_b < start_a + window as u32 {
        return;
    }
    candidates.push(Candidate {
        file_a,
        file_b,
        start_a,
        start_b,
    });
}

fn pair_bucket(
    bucket: &[Seed],
    span: usize,
    files: &[&SourceFile],
    config: &Config,
    scratch: &mut encode::SpanScratch,
    candidates: &mut Vec<Candidate>,
) {
    let window = config.seed_window;
    if bucket.len() <= config.max_bucket {
        for i in 0..bucket.len() {
            for j in i + 1..bucket.len() {
                push_pair(candidates, bucket[i], bucket[j], window);
            }
        }
        return;
    }
    let star = |hub: Seed, members: &[Seed], candidates: &mut Vec<Candidate>| {
        for &seed in members.iter().filter(|&&seed| seed != hub) {
            push_pair(candidates, hub.min(seed), hub.max(seed), window);
        }
    };
    let refined = span > window;
    let next = (span * 2).min(MAX_REFINED_SPAN);
    let reach = |seed: &Seed| (files[seed.1 as usize].hashes.len() - seed.2 as usize).min(next);
    if bucket.iter().all(|seed| reach(seed) <= span) {
        if refined {
            star(bucket[0], bucket, candidates);
        }
        return;
    }
    let mut keyed: Vec<((u64, usize), Seed)> = bucket
        .iter()
        .map(|&seed| {
            let length = reach(&seed);
            let hashes: &[u64] = &files[seed.1 as usize].hashes;
            let key = encode::span_fingerprint(
                scratch,
                hashes,
                seed.2 as usize,
                length,
                config.parameterize_literals,
            );
            ((key, length), seed)
        })
        .collect();
    keyed.sort_unstable_by_key(|&(key, (_, file, start))| (key, file, start));
    let hub = bucket[0];
    let mut hub_group: Vec<Seed> = vec![hub];
    let mut group: Vec<Seed> = Vec::new();
    for (index, &(key, seed)) in keyed.iter().enumerate() {
        group.push(seed);
        if keyed
            .get(index + 1)
            .is_some_and(|following| following.0 == key)
        {
            continue;
        }
        if group.len() > config.max_bucket {
            pair_bucket(&group, key.1, files, config, scratch, candidates);
        }
        if group[0] == hub {
            hub_group.clone_from(&group);
        }
        group.clear();
    }
    if refined {
        let outside: Vec<Seed> = bucket
            .iter()
            .copied()
            .filter(|seed| hub_group.binary_search(seed).is_err())
            .collect();
        star(hub, &outside, candidates);
        if let Some(&other) = outside.first() {
            star(other, &hub_group[1..], candidates);
        }
    }
}

const SIGNATURE_CACHE_MAX_TOKENS: usize = 1 << 25;

fn total_tokens(files: &[&SourceFile]) -> usize {
    files.iter().map(|file| file.tokens.len()).sum()
}
const BUCKET_SORT_MIN: usize = 1 << 13;
const BUCKET_TARGET: usize = 8192;
const BUCKET_MAX_BITS: u32 = 16;
const BUCKET_MIX: u64 = 0x9E37_79B9_7F4A_7C15;

fn bucket_bits(len: usize) -> u32 {
    let target = (len / BUCKET_TARGET).max(1);
    let bits = usize::BITS - (target - 1).leading_zeros();
    bits.clamp(4, BUCKET_MAX_BITS)
}

#[derive(Clone, Copy)]
struct SendPtr<T>(*mut T);

// SAFETY: the pointer is only dereferenced from the scatter loop, where every
// chunk writes to a disjoint set of positions.
unsafe impl<T: Send> Send for SendPtr<T> {}
unsafe impl<T: Sync> Sync for SendPtr<T> {}

impl<T> SendPtr<T> {
    /// # Safety
    /// `position` must be in bounds and not written by any other caller.
    #[inline]
    unsafe fn write(self, position: usize, value: T) {
        unsafe { self.0.add(position).write(value) };
    }
}

fn bucket_partition<T: Copy + Send + Sync>(
    items: &mut Vec<T>,
    scratch: &mut Vec<T>,
    bits: u32,
    bucket_key: impl Fn(&T) -> u64 + Sync,
) -> Vec<u32> {
    let n = items.len();
    let bucket_count = 1usize << bits;
    let shift = 64 - bits;
    let bucket_of = |item: &T| (bucket_key(item) >> shift) as usize;

    let threads = rayon::current_num_threads().max(1);
    let chunk_count = (threads * 4).min(n).max(1);
    let chunk_size = n.div_ceil(chunk_count);
    let chunk_count = n.div_ceil(chunk_size);
    let mut counts = vec![0u32; chunk_count * bucket_count];
    counts
        .par_chunks_mut(bucket_count)
        .enumerate()
        .for_each(|(chunk, hist)| {
            let start = chunk * chunk_size;
            let end = (start + chunk_size).min(n);
            for item in &items[start..end] {
                hist[bucket_of(item)] += 1;
            }
        });

    let mut boundaries = vec![0u32; bucket_count + 1];
    boundaries[1..]
        .par_iter_mut()
        .enumerate()
        .for_each(|(bucket, total)| {
            let mut sum = 0u32;
            for chunk in 0..chunk_count {
                sum += counts[chunk * bucket_count + bucket];
            }
            *total = sum;
        });
    let mut running_total = 0u32;
    for bucket in 0..bucket_count {
        let total = boundaries[bucket + 1];
        boundaries[bucket] = running_total;
        running_total += total;
    }
    boundaries[bucket_count] = running_total;

    let mut running: Vec<u32> = boundaries[..bucket_count].to_vec();
    for chunk in 0..chunk_count {
        let row = &mut counts[chunk * bucket_count..(chunk + 1) * bucket_count];
        for (bucket, slot) in row.iter_mut().enumerate() {
            let count = *slot;
            *slot = running[bucket];
            running[bucket] += count;
        }
    }

    scratch.clear();
    scratch.reserve(n);
    let dst = SendPtr(scratch.as_mut_ptr());
    let source: &[T] = items.as_slice();
    counts
        .par_chunks(bucket_count)
        .enumerate()
        .for_each(move |(chunk, starts)| {
            let start = chunk * chunk_size;
            let end = (start + chunk_size).min(n);
            let mut cursor = starts.to_vec();
            for item in &source[start..end] {
                let bucket = bucket_of(item);
                let position = cursor[bucket] as usize;
                cursor[bucket] += 1;
                // SAFETY: each (chunk, bucket) owns a disjoint output range.
                unsafe { dst.write(position, *item) };
            }
        });
    // SAFETY: the scatter above wrote every position exactly once.
    unsafe { scratch.set_len(n) };
    std::mem::swap(items, scratch);
    boundaries
}

fn bucket_slices_mut<'a, T>(items: &'a mut [T], boundaries: &[u32]) -> Vec<&'a mut [T]> {
    let mut slices: Vec<&mut [T]> = Vec::with_capacity(boundaries.len());
    let mut rest = items;
    for window in boundaries.windows(2) {
        let len = (window[1] - window[0]) as usize;
        if len == 0 {
            continue;
        }
        let (bucket, tail) = rest.split_at_mut(len);
        slices.push(bucket);
        rest = tail;
    }
    slices
}

fn sort_buckets<T: Copy + Send + Sync>(
    items: &mut [T],
    boundaries: &[u32],
    key: &(impl Fn(&T) -> u64 + Sync),
) {
    bucket_slices_mut(items, boundaries)
        .into_par_iter()
        .for_each(|bucket| bucket.sort_by_key(key));
}

fn sort_seeds(seeds: &mut Vec<(u64, u32, u32)>, scratch: &mut Vec<(u64, u32, u32)>) {
    if seeds.len() < BUCKET_SORT_MIN {
        seeds.par_sort_unstable();
        return;
    }
    let bits = bucket_bits(seeds.len());
    let boundaries = bucket_partition(seeds, scratch, bits, |seed| seed.0);
    let key = |seed: &(u64, u32, u32)| {
        ((seed.0 as u128) << 64) | ((seed.1 as u128) << 32) | seed.2 as u128
    };
    bucket_slices_mut(seeds, &boundaries)
        .into_par_iter()
        .for_each(|bucket| bucket.sort_unstable_by_key(key));
}

pub fn detect(files: &[&SourceFile], config: &Config) -> Vec<CloneGroup> {
    detect_filtered(files, config, None)
}

pub fn detect_filtered(
    files: &[&SourceFile],
    config: &Config,
    allowed: Option<&FastSet<u64>>,
) -> Vec<CloneGroup> {
    detect_with_seeds(files, config, allowed, allowed.is_some())
}

fn detect_with_seeds(
    files: &[&SourceFile],
    config: &Config,
    allowed: Option<&FastSet<u64>>,
    include_interior: bool,
) -> Vec<CloneGroup> {
    let started = std::time::Instant::now();
    let window = config.seed_window;
    let parameterize_literals = config.parameterize_literals;
    // The cache bounds memory for long-running servers; `allowed`-filtered runs
    // (LSP incremental detection) must respect the same cap or a large project
    // would cache signatures for every file indefinitely.
    let cache_signatures = total_tokens(files) < SIGNATURE_CACHE_MAX_TOKENS;
    let mut interior = vec![Vec::new(); files.len()];
    let mut seeds: Vec<(u64, u32, u32)> = interior
        .par_iter_mut()
        .enumerate()
        .flat_map_iter(|(file_index, interior)| {
            let file = files[file_index];
            if window == 0 || file.tokens.len() < window {
                return Vec::new();
            }
            let mut local = Vec::with_capacity(file.tokens.len() - window + 1);
            file.for_each_window_signature(
                window,
                parameterize_literals,
                cache_signatures,
                |signatures| {
                    // A targeted query may select only an interior window. Equal units
                    // have the same first selected window wholly inside their bounds.
                    let mut next_seed = None;
                    for (start, &signature) in signatures.iter().enumerate().rev() {
                        if allowed.is_none_or(|allowed| allowed.contains(&signature)) {
                            local.push((signature, file_index as u32, start as u32));
                            next_seed = Some((signature, (start + window) as u32));
                            continue;
                        }
                        if include_interior && let Some((anchor, window_end)) = next_seed {
                            let token = &file.tokens[start];
                            for end in [token.unit_end_of_start, token.container_end_of_start] {
                                if end < window_end {
                                    continue;
                                }
                                interior.push((
                                    anchor,
                                    Occurrence {
                                        file: file_index as u32,
                                        start: start as u32,
                                        end,
                                    },
                                ));
                            }
                        }
                    }
                },
            );
            local
        })
        .collect();
    let mut seed_scratch: Vec<(u64, u32, u32)> = Vec::new();
    sort_seeds(&mut seeds, &mut seed_scratch);
    drop(seed_scratch);
    let seed_count = seeds.len();
    let seed_ms = started.elapsed().as_millis();

    let mut candidates = Vec::new();
    let mut span_scratch = encode::SpanScratch::default();
    let mut oversized: Vec<&[Seed]> = Vec::new();
    let mut index = 0;
    while index < seeds.len() {
        let mut end = index + 1;
        while end < seeds.len() && seeds[end].0 == seeds[index].0 {
            end += 1;
        }
        let bucket = &seeds[index..end];
        if bucket.len() > config.max_bucket {
            oversized.push(bucket);
        } else if bucket.len() >= 2 {
            pair_bucket(
                bucket,
                window,
                files,
                config,
                &mut span_scratch,
                &mut candidates,
            );
        }
        index = end;
    }
    let mut by_anchor = FastMap::<_, Vec<_>>::default();
    for (signature, occ) in interior.into_iter().flatten() {
        by_anchor.entry(signature).or_default().push(occ);
    }
    let unit_groups: Vec<Vec<Occurrence>> = oversized
        .par_iter()
        .map_init(ClusterScratch::default, |scratch, bucket| {
            let interior = by_anchor
                .get(&bucket[0].0)
                .map(Vec::as_slice)
                .unwrap_or_default();
            frequent_unit_groups(bucket, interior, files, config, scratch)
        })
        .flatten()
        .collect();
    let refined: Vec<Vec<Candidate>> = oversized
        .par_iter()
        .map_init(encode::SpanScratch::default, |scratch, bucket| {
            let mut local = Vec::new();
            pair_bucket(bucket, window, files, config, scratch, &mut local);
            local
        })
        .collect();
    drop(oversized);
    candidates.extend(refined.into_iter().flatten());
    drop(seeds);
    let mut candidate_scratch: Vec<Candidate> = Vec::new();
    let candidate_boundaries = if candidates.len() < BUCKET_SORT_MIN {
        candidates.par_sort_by_key(|candidate| (candidate.file_a, candidate.file_b));
        None
    } else {
        let bits = bucket_bits(candidates.len());
        let boundaries = bucket_partition(&mut candidates, &mut candidate_scratch, bits, |item| {
            pair_key(item).wrapping_mul(BUCKET_MIX)
        });
        sort_buckets(&mut candidates, &boundaries, &pair_key);
        Some(boundaries)
    };
    drop(candidate_scratch);
    let candidate_count = candidates.len();
    let candidate_ms = started.elapsed().as_millis();

    let mut groups: Vec<(u64, &[Candidate])> = Vec::new();
    match &candidate_boundaries {
        Some(boundaries) => {
            for window in boundaries.windows(2) {
                let bucket = &candidates[window[0] as usize..window[1] as usize];
                push_groups(bucket, &mut groups);
            }
        }
        None => push_groups(&candidates, &mut groups),
    }
    drop(candidate_boundaries);
    groups.sort_unstable_by_key(|(key, _)| *key);
    let processed: Vec<Vec<(Occurrence, Occurrence)>> = groups
        .par_iter()
        .map_init(
            || (Bijection::new(), CoverIndex::default()),
            |(bijection, cover), (_, candidates)| {
                let matches = process_group(files, candidates, window, config, bijection, cover);
                finalize_pair(files, matches, config)
            },
        )
        .collect();
    drop(groups);
    drop(candidates);
    let mut matches: Vec<(Occurrence, Occurrence)> =
        Vec::with_capacity(processed.iter().map(Vec::len).sum());
    for list in processed {
        matches.extend(list);
    }
    let extend_ms = started.elapsed().as_millis();
    let groups = cluster(files, matches, unit_groups, config, cache_signatures);
    let cluster_ms = started.elapsed().as_millis() - extend_ms;
    tracing::debug!(
        seed_ms,
        candidate_ms,
        extend_ms,
        cluster_ms,
        total_ms = started.elapsed().as_millis(),
        seeds = seed_count,
        candidates = candidate_count,
        groups = groups.len(),
        "detect"
    );
    groups
}

pub fn span_window_signatures(
    file: &SourceFile,
    start: usize,
    end: usize,
    config: &Config,
) -> FastSet<u64> {
    let window = config.seed_window;
    let mut allowed = FastSet::default();
    let total = file.tokens.len();
    if window == 0 || total < window || start >= end || end > total {
        return allowed;
    }
    let first = start.saturating_sub(window - 1);
    let last = end - 1;
    // Same memory bound as detect_filtered: a long-running server must not
    // cache signature vectors for arbitrarily large files.
    let cache = file.tokens.len() < SIGNATURE_CACHE_MAX_TOKENS;
    file.for_each_window_signature(window, config.parameterize_literals, cache, |signatures| {
        for window_start in first..=last {
            if let Some(&signature) = signatures.get(window_start) {
                allowed.insert(signature);
            }
        }
    });
    allowed
}

pub fn detect_in_spans(
    files: &[&SourceFile],
    spans: &[(usize, usize, usize)],
    config: &Config,
) -> Vec<CloneGroup> {
    let mut allowed = FastSet::default();
    for &(target, start, end) in spans {
        allowed.extend(span_window_signatures(files[target], start, end, config));
    }
    let mut unlimited = config.clone();
    unlimited.max_groups = None;
    let partial = spans
        .iter()
        .any(|&(id, start, end)| start != 0 || end != files[id].tokens.len());
    let mut groups: Vec<CloneGroup> = detect_with_seeds(files, &unlimited, Some(&allowed), partial)
        .into_iter()
        .filter(|group| {
            group.occurrences.iter().any(|o| {
                spans.iter().any(|&(target, start, end)| {
                    o.file as usize == target && (o.start as usize) < end && o.end as usize > start
                })
            })
        })
        .collect();
    if let Some(limit) = config.max_groups {
        groups.truncate(limit);
    }
    groups
}

const COVER_NONE: u32 = u32::MAX;
const COVER_INDEX_MIN_CANDIDATES: usize = 4096;
const COMPLETE_RANGES_MAX_TOKENS: usize = 4096;

#[derive(Default)]
struct CoverIndex {
    heads: Vec<u32>,
    entries: Vec<(u32, u32, u32)>,
}

impl CoverIndex {
    fn reset(&mut self, tokens: usize) {
        if self.heads.len() < tokens {
            self.heads.resize(tokens, COVER_NONE);
        }
        self.heads[..tokens].fill(COVER_NONE);
        self.entries.clear();
    }

    fn insert(&mut self, start: u32, end: u32, b_start: u32, b_end: u32) {
        for position in start..end {
            let next = self.heads[position as usize];
            self.entries.push((next, b_start, b_end));
            self.heads[position as usize] = (self.entries.len() - 1) as u32;
        }
    }

    fn covers(&self, start_a: u32, start_b: u32) -> bool {
        let mut entry = self.heads[start_a as usize];
        while entry != COVER_NONE {
            let (next, b_start, b_end) = self.entries[entry as usize];
            if b_start <= start_b && start_b < b_end {
                return true;
            }
            entry = next;
        }
        false
    }
}

fn process_group(
    files: &[&SourceFile],
    candidates: &[Candidate],
    window: usize,
    config: &Config,
    bijection: &mut Bijection,
    cover: &mut CoverIndex,
) -> Vec<(Occurrence, Occurrence)> {
    let mut recorded: Vec<(Occurrence, Occurrence)> = Vec::new();
    let indexed = candidates.len() >= COVER_INDEX_MIN_CANDIDATES;
    if indexed {
        let tokens_a = files[candidates[0].file_a as usize].tokens.len();
        cover.reset(tokens_a);
    }
    for candidate in candidates {
        let covered = if indexed {
            cover.covers(candidate.start_a, candidate.start_b)
        } else {
            recorded.iter().any(|(a, b)| {
                a.start <= candidate.start_a
                    && candidate.start_a < a.end
                    && b.start <= candidate.start_b
                    && candidate.start_b < b.end
            })
        };
        if covered {
            continue;
        }
        let Some(pair) = extend_match(files, candidate, window, config, bijection) else {
            continue;
        };
        if indexed {
            cover.insert(pair.0.start, pair.0.end, pair.1.start, pair.1.end);
        }
        recorded.push(pair);
    }
    recorded
}

fn finalize_pair(
    files: &[&SourceFile],
    matches: Vec<(Occurrence, Occurrence)>,
    config: &Config,
) -> Vec<(Occurrence, Occurrence)> {
    let mut chain = chain_merge(matches);
    chain.retain(|(a, b)| {
        meets_min_lines(files[a.file as usize], a, config.min_lines)
            && meets_min_lines(files[b.file as usize], b, config.min_lines)
    });
    chain
}

fn chain_merge(mut matches: Vec<(Occurrence, Occurrence)>) -> Vec<(Occurrence, Occurrence)> {
    matches.sort_unstable_by_key(|(a, b)| (a.start, b.start));
    let mut chain: Vec<(Occurrence, Occurrence)> = Vec::new();
    for (a, b) in matches {
        if let Some((la, lb)) = chain.last_mut()
            && a.start == la.end
            && b.start == lb.end
            && aligned(la, lb, &a, &b)
        {
            *la = Occurrence {
                file: la.file,
                start: la.start,
                end: la.end.max(a.end),
            };
            *lb = Occurrence {
                file: lb.file,
                start: lb.start,
                end: lb.end.max(b.end),
            };
            continue;
        }
        chain.push((a, b));
    }
    chain
}

fn extend_match(
    files: &[&SourceFile],
    candidate: &Candidate,
    window: usize,
    config: &Config,
    bijection: &mut Bijection,
) -> Option<(Occurrence, Occurrence)> {
    let file_a = candidate.file_a as usize;
    let file_b = candidate.file_b as usize;
    let hashes_a = files[file_a].hashes.as_slice();
    let hashes_b = files[file_b].hashes.as_slice();
    let start_a = candidate.start_a as usize;
    let start_b = candidate.start_b as usize;
    bijection.clear();
    for i in 0..window {
        if !compatible(
            hashes_a,
            start_a + i,
            hashes_b,
            start_b + i,
            bijection,
            config.parameterize_literals,
        ) {
            return None;
        }
    }
    let mut left = 0usize;
    while start_a > left && start_b > left {
        if !compatible(
            hashes_a,
            start_a - left - 1,
            hashes_b,
            start_b - left - 1,
            bijection,
            config.parameterize_literals,
        ) {
            break;
        }
        left += 1;
    }
    let mut right = window;
    while start_a + right < hashes_a.len() && start_b + right < hashes_b.len() {
        if !compatible(
            hashes_a,
            start_a + right,
            hashes_b,
            start_b + right,
            bijection,
            config.parameterize_literals,
        ) {
            break;
        }
        right += 1;
    }
    Some((
        Occurrence {
            file: candidate.file_a,
            start: candidate.start_a - left as u32,
            end: candidate.start_a + right as u32,
        },
        Occurrence {
            file: candidate.file_b,
            start: candidate.start_b - left as u32,
            end: candidate.start_b + right as u32,
        },
    ))
}

#[inline]
fn compatible(
    hashes_a: &[u64],
    index_a: usize,
    hashes_b: &[u64],
    index_b: usize,
    bijection: &mut Bijection,
    parameterize_literals: bool,
) -> bool {
    let hash_a = hashes_a[index_a];
    let hash_b = hashes_b[index_b];
    let tag = hash_a >> 62;
    if tag != hash_b >> 62 {
        return false;
    }
    match tag {
        encode::FIXED_BITS => hash_a == hash_b,
        encode::IDENTIFIER_BITS => bijection.insert(hash_a, hash_b),
        _ => {
            if parameterize_literals {
                bijection.insert(hash_a, hash_b)
            } else {
                hash_a == hash_b
            }
        }
    }
}

const BIJECTION_MIN_BITS: u32 = 8;
const SLOT_MIX: u64 = 0x9E37_79B9_7F4A_7C15;

struct BijectionTable {
    keys: Vec<u64>,
    values: Vec<u64>,
    stamps: Vec<u32>,
    bits: u32,
}

impl BijectionTable {
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            values: Vec::new(),
            stamps: Vec::new(),
            bits: 0,
        }
    }

    #[inline]
    fn slot(key: u64, bits: u32) -> usize {
        (key.wrapping_mul(SLOT_MIX) >> (64 - bits)) as usize
    }

    fn allocate(&mut self) {
        let cap = 1usize << BIJECTION_MIN_BITS;
        self.keys = vec![0; cap];
        self.values = vec![0; cap];
        self.stamps = vec![0; cap];
        self.bits = BIJECTION_MIN_BITS;
    }

    fn find(&self, generation: u32, key: u64) -> Option<u64> {
        if self.keys.is_empty() {
            return None;
        }
        let mask = (1usize << self.bits) - 1;
        let mut index = Self::slot(key, self.bits);
        while self.stamps[index] == generation {
            if self.keys[index] == key {
                return Some(self.values[index]);
            }
            index = (index + 1) & mask;
        }
        None
    }

    fn insert_new(&mut self, generation: u32, live: usize, key: u64, value: u64) {
        if self.keys.is_empty() {
            self.allocate();
        } else if (live + 1) * 2 > 1usize << self.bits {
            self.grow(generation);
        }
        let mask = (1usize << self.bits) - 1;
        let mut index = Self::slot(key, self.bits);
        while self.stamps[index] == generation {
            index = (index + 1) & mask;
        }
        self.stamps[index] = generation;
        self.keys[index] = key;
        self.values[index] = value;
    }

    fn grow(&mut self, generation: u32) {
        let bits = self.bits + 2;
        let cap = 1usize << bits;
        let mut keys = vec![0u64; cap];
        let mut values = vec![0u64; cap];
        let mut stamps = vec![0u32; cap];
        let mask = cap - 1;
        for index in 0..self.keys.len() {
            if self.stamps[index] != generation {
                continue;
            }
            let key = self.keys[index];
            let mut slot = (key.wrapping_mul(SLOT_MIX) >> (64 - bits)) as usize;
            while stamps[slot] == generation {
                slot = (slot + 1) & mask;
            }
            stamps[slot] = generation;
            keys[slot] = key;
            values[slot] = self.values[index];
        }
        self.keys = keys;
        self.values = values;
        self.stamps = stamps;
        self.bits = bits;
    }

    fn invalidate(&mut self) {
        self.stamps.iter_mut().for_each(|stamp| *stamp = 0);
    }
}

struct Bijection {
    forward: BijectionTable,
    reverse: BijectionTable,
    generation: u32,
    live: usize,
}

impl Bijection {
    fn new() -> Self {
        Self {
            forward: BijectionTable::new(),
            reverse: BijectionTable::new(),
            generation: 1,
            live: 0,
        }
    }

    fn clear(&mut self) {
        self.generation += 1;
        if self.generation == 0 {
            self.forward.invalidate();
            self.reverse.invalidate();
            self.generation = 1;
        }
        self.live = 0;
    }

    fn insert(&mut self, a: u64, b: u64) -> bool {
        if let Some(mapped) = self.forward.find(self.generation, a) {
            return mapped == b;
        }
        if let Some(mapped) = self.reverse.find(self.generation, b) {
            return mapped == a;
        }
        self.forward.insert_new(self.generation, self.live, a, b);
        self.reverse.insert_new(self.generation, self.live, b, a);
        self.live += 1;
        true
    }
}

fn aligned(la: &Occurrence, lb: &Occurrence, a: &Occurrence, b: &Occurrence) -> bool {
    (la.start as i64 - lb.start as i64) == (a.start as i64 - b.start as i64)
}

struct Dsu {
    parent: Vec<usize>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        let mut root = x;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        while self.parent[x] != x {
            let next = self.parent[x];
            self.parent[x] = root;
            x = next;
        }
        root
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[ra] = rb;
        }
    }
}

fn cluster(
    files: &[&SourceFile],
    matches: Vec<(Occurrence, Occurrence)>,
    unit_groups: Vec<Vec<Occurrence>>,
    config: &Config,
    cache_meta: bool,
) -> Vec<CloneGroup> {
    if matches.is_empty() && unit_groups.is_empty() {
        return Vec::new();
    }
    let mut occurrences: Vec<Occurrence> = Vec::with_capacity(matches.len() * 2);
    let mut id_of: FastMap<Occurrence, usize> = FastMap::default();
    id_of.reserve(matches.len() * 2);
    let mut dsu = Dsu::new(matches.len() * 2);
    let mut metas: FastMap<u32, Arc<SpanMeta>> = FastMap::default();
    for (a, b) in &matches {
        let ia = *id_of.entry(*a).or_insert_with(|| {
            let id = occurrences.len();
            occurrences.push(*a);
            id
        });
        let ib = *id_of.entry(*b).or_insert_with(|| {
            let id = occurrences.len();
            occurrences.push(*b);
            id
        });
        dsu.union(ia, ib);
        for occ in [a, b] {
            metas.entry(occ.file).or_insert_with(|| {
                let file = files[occ.file as usize];
                if cache_meta {
                    file.cached_span_meta(|| compute_span_meta(file)).clone()
                } else {
                    Arc::new(compute_span_meta(file))
                }
            });
        }
    }

    let mut roots: FastMap<usize, Vec<usize>> = FastMap::default();
    roots.reserve(occurrences.len());
    for id in 0..occurrences.len() {
        roots.entry(dsu.find(id)).or_default().push(id);
    }

    let components: Vec<&Vec<usize>> = roots.values().collect();
    let mut refined_groups: Vec<Vec<Occurrence>> = components
        .par_iter()
        .map_init(ClusterScratch::default, |scratch, ids| {
            let mut occs: Vec<Occurrence> = ids.iter().map(|&id| occurrences[id]).collect();
            occs.sort();
            let occs = drop_contained(occs);
            if occs.len() < config.min_occurrences {
                return Vec::new();
            }
            let classes = representative_classes(files, &occs, config, scratch);
            classes
                .into_iter()
                .flat_map(|(representative, merged)| {
                    refine_groups(files, &metas, &merged, representative, config, scratch)
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect::<Vec<Vec<Vec<Occurrence>>>>()
        .into_iter()
        .flatten()
        .collect();
    refined_groups.extend(maximal_unit_groups(unit_groups));
    // Refined groups are disjoint by construction (classes and units do not
    // overlap), but merging any that share an occurrence keeps the output
    // well-formed if refinement ever starts overlapping.
    let mut dsu = Dsu::new(refined_groups.len());
    let mut seen_occurrence: FastMap<Occurrence, usize> = FastMap::default();
    for (index, group) in refined_groups.iter().enumerate() {
        for occ in group {
            match seen_occurrence.entry(*occ) {
                Entry::Occupied(entry) => {
                    dsu.union(index, *entry.get());
                }
                Entry::Vacant(entry) => {
                    entry.insert(index);
                }
            }
        }
    }
    let mut by_unit: FastMap<usize, Vec<Occurrence>> = FastMap::default();
    for (index, group) in refined_groups.into_iter().enumerate() {
        by_unit.entry(dsu.find(index)).or_default().extend(group);
    }

    let mut seen = BTreeSet::new();
    let mut groups: Vec<CloneGroup> = Vec::new();
    for merged in by_unit.into_values() {
        let merged = drop_self_overlapping(merged);
        if merged.len() < config.min_occurrences || !seen.insert(merged.clone()) {
            continue;
        }
        let token_count = merged
            .iter()
            .map(|o| (o.end - o.start) as usize)
            .min()
            .unwrap_or(0);
        if !merged
            .iter()
            .all(|o| meets_min_lines(files[o.file as usize], o, config.min_lines))
        {
            continue;
        }
        if config.filter_boilerplate && is_boilerplate(files, &merged) {
            continue;
        }
        let clone_type = classify_type(files, &merged);
        if config
            .types
            .as_ref()
            .is_some_and(|types| !types.contains(&clone_type))
        {
            continue;
        }
        groups.push(CloneGroup {
            occurrences: merged,
            token_count,
            clone_type,
        });
    }
    groups.sort_by(|g1, g2| {
        g2.token_count.cmp(&g1.token_count).then_with(|| {
            let k1 = (g1.occurrences[0].file, g1.occurrences[0].start);
            let k2 = (g2.occurrences[0].file, g2.occurrences[0].start);
            k1.cmp(&k2)
        })
    });
    if let Some(limit) = config.max_groups {
        groups.truncate(limit);
    }
    groups
}

fn maximal_unit_groups(groups: Vec<Vec<Occurrence>>) -> Vec<Vec<Occurrence>> {
    // Nested units are redundant when every copy is at the same token offset
    // inside the same set of enclosing copies. Different occurrence sets survive.
    let mut layouts = FastMap::<Vec<_>, Vec<_>>::default();
    for group in groups {
        let first = i64::from(group[0].start);
        let layout = group
            .iter()
            .map(|o| (o.file, i64::from(o.start) - first))
            .collect();
        layouts.entry(layout).or_default().push(group);
    }
    let mut maximal = Vec::new();
    for mut groups in layouts.into_values() {
        groups.sort_unstable_by_key(|group| (group[0].start, std::cmp::Reverse(group[0].end)));
        let mut end = 0;
        for group in groups {
            if group[0].end > end {
                end = group[0].end;
                maximal.push(group);
            }
        }
    }
    maximal
}

fn drop_contained(occs: Vec<Occurrence>) -> Vec<Occurrence> {
    let mut kept: Vec<Occurrence> = Vec::new();
    for occ in occs {
        if let Some(last) = kept.last()
            && last.file == occ.file
            && last.start <= occ.start
            && occ.end <= last.end
        {
            continue;
        }
        kept.push(occ);
    }
    kept
}

/// Sorts, dedupes, and drops same-file occurrences that overlap an already
/// kept one: shifted self-matches in periodic code are not meaningful clone
/// occurrences (AGENTS.md §4.7).
fn drop_self_overlapping(mut occs: Vec<Occurrence>) -> Vec<Occurrence> {
    occs.sort();
    occs.dedup();
    let mut kept: Vec<Occurrence> = Vec::with_capacity(occs.len());
    for occ in occs {
        if let Some(last) = kept.last()
            && last.file == occ.file
            && occ.start < last.end
        {
            continue;
        }
        kept.push(occ);
    }
    kept
}

fn refine_groups(
    files: &[&SourceFile],
    metas: &FastMap<u32, Arc<SpanMeta>>,
    occurrences: &[Occurrence],
    representative: Occurrence,
    config: &Config,
    scratch: &mut ClusterScratch,
) -> Option<Vec<Vec<Occurrence>>> {
    let representative_index = occurrences.iter().position(|occ| *occ == representative)?;
    let expanded: Option<Vec<Occurrence>> = occurrences
        .iter()
        .map(|occ| {
            let meta = metas.get(&occ.file)?;
            let file = files[occ.file as usize];
            snap_out(file, meta, occ.start as usize, occ.end as usize).map(|(start, end)| {
                Occurrence {
                    file: occ.file,
                    start: start as u32,
                    end: end as u32,
                }
            })
        })
        .collect();
    let aligned: Vec<Occurrence> = match expanded {
        Some(candidates)
            if candidates.iter().all(|occ| {
                occurrences_match(
                    files,
                    candidates[representative_index],
                    *occ,
                    config,
                    &mut scratch.span,
                )
            }) =>
        {
            candidates
        }
        _ => {
            let base = files[representative.file as usize];
            let base_meta = metas.get(&representative.file)?;
            complete_ranges(
                base,
                base_meta,
                representative.start as usize,
                representative.end as usize,
                &mut scratch.complete,
            );
            let (run_start, run_end) =
                scratch
                    .complete
                    .ranges
                    .iter()
                    .copied()
                    .find(|&(start, end)| {
                        let head = start as u32 - representative.start;
                        let tail = representative.end - end as u32;
                        occurrences.iter().all(|occ| {
                            metas.get(&occ.file).is_some_and(|meta| {
                                is_complete_span(
                                    files[occ.file as usize],
                                    meta,
                                    (occ.start + head) as usize,
                                    (occ.end - tail) as usize,
                                )
                            })
                        })
                    })?;
            let head = run_start as u32 - representative.start;
            let tail = representative.end - run_end as u32;
            occurrences
                .iter()
                .map(|occ| Occurrence {
                    file: occ.file,
                    start: occ.start + head,
                    end: occ.end - tail,
                })
                .collect()
        }
    };

    let base = aligned[representative_index];
    let file = files[base.file as usize];
    let mut groups = Vec::new();
    for (unit_start, unit_end) in top_level_units(file, base.start as usize, base.end as usize) {
        let head = unit_start as u32 - base.start;
        let tail = base.end - unit_end as u32;
        let mut refined = Vec::with_capacity(aligned.len());
        let mut single = true;
        for occ in &aligned {
            let start = occ.start + head;
            let end = occ.end - tail;
            if !is_single_unit_span(files[occ.file as usize], start as usize, end as usize) {
                single = false;
                break;
            }
            refined.push(Occurrence {
                file: occ.file,
                start,
                end,
            });
        }
        if !single {
            continue;
        }
        let representative = refined[representative_index];
        if refined
            .iter()
            .all(|occ| occurrences_match(files, representative, *occ, config, &mut scratch.span))
        {
            groups.push(refined);
        }
    }
    if groups.is_empty() {
        None
    } else {
        Some(groups)
    }
}

fn top_level_units(file: &SourceFile, start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut units = Vec::new();
    let mut index = start;
    while index < end {
        let token = &file.tokens[index];
        let mut best: Option<usize> = None;
        if token.unit_start() {
            let unit_end = token.unit_end_of_start as usize;
            if unit_end <= end {
                best = Some(unit_end);
            }
        }
        if token.container_start() {
            let unit_end = token.container_end_of_start as usize;
            if unit_end <= end && best.is_none_or(|current| unit_end > current) {
                best = Some(unit_end);
            }
        }
        let Some(unit_end) = best else {
            return Vec::new();
        };
        units.push((index, unit_end));
        index = unit_end;
    }
    units
}

fn is_single_unit_span(file: &SourceFile, start: usize, end: usize) -> bool {
    if start >= end || end > file.tokens.len() {
        return false;
    }
    let token = &file.tokens[start];
    (token.unit_start() && token.unit_end_of_start as usize == end)
        || (token.container_start() && token.container_end_of_start as usize == end)
}

fn compute_span_meta(file: &SourceFile) -> SpanMeta {
    let total = file.tokens.len();
    let mut pairs = vec![u32::MAX; total];
    let mut balance = Vec::with_capacity(total + 1);
    balance.push(0i32);
    let mut stack: Vec<usize> = Vec::new();
    for (index, token) in file.tokens.iter().enumerate() {
        let delta = if token.bracket_open() {
            stack.push(index);
            1
        } else if token.bracket_close() {
            if let Some(open) = stack.pop() {
                pairs[open] = index as u32;
                pairs[index] = open as u32;
            }
            -1
        } else {
            0
        };
        balance.push(balance[index] + delta);
    }
    let mut next_lower = vec![u32::MAX; total + 1];
    let mut monotonic: Vec<usize> = Vec::new();
    for index in 0..=total {
        while let Some(&top) = monotonic.last() {
            if balance[index] < balance[top] {
                next_lower[top] = index as u32;
                monotonic.pop();
            } else {
                break;
            }
        }
        monotonic.push(index);
    }
    SpanMeta {
        pairs,
        balance,
        next_lower,
    }
}

fn is_complete_span(file: &SourceFile, meta: &SpanMeta, start: usize, end: usize) -> bool {
    if start >= end || end > file.tokens.len() {
        return false;
    }
    if !file.tokens[start].unit_start() || !file.tokens[end - 1].unit_end() {
        return false;
    }
    if meta.balance[end] != meta.balance[start] || meta.next_lower[start] <= end as u32 {
        return false;
    }
    for index in start..end - 1 {
        let token = &file.tokens[index];
        if token.unit_start() && token.unit_end_of_start as usize > end {
            return false;
        }
        if token.unit_end() && (token.unit_start_of_end as usize) < start {
            return false;
        }
    }
    let last = &file.tokens[end - 1];
    !(last.unit_start() && last.unit_end_of_start as usize > end)
}

fn snap_out(
    file: &SourceFile,
    meta: &SpanMeta,
    start: usize,
    end: usize,
) -> Option<(usize, usize)> {
    let total = file.tokens.len();
    if start >= end || end > total {
        return None;
    }
    let mut snap_start = start;
    while snap_start > 0 && !file.tokens[snap_start].unit_start() {
        snap_start -= 1;
    }
    let mut snap_end = end;
    while snap_end < total && !file.tokens[snap_end - 1].unit_end() {
        snap_end += 1;
    }
    if !file.tokens[snap_start].unit_start()
        || snap_end > total
        || !file.tokens[snap_end - 1].unit_end()
    {
        return None;
    }
    for _ in 0..32 {
        if is_complete_span(file, meta, snap_start, snap_end) {
            return Some((snap_start, snap_end));
        }
        let mut changed = false;
        let mut first_open: Option<usize> = None;
        let mut depth = 0usize;
        for index in snap_start..snap_end {
            let token = &file.tokens[index];
            if token.bracket_open() {
                if depth == 0 {
                    first_open = Some(index);
                }
                depth += 1;
            } else if token.bracket_close() {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    first_open = None;
                }
            }
        }
        if let Some(first_open) = first_open {
            let close = meta.pairs[first_open];
            if close == u32::MAX {
                return None;
            }
            snap_end = close as usize + 1;
            changed = true;
        } else {
            let mut index = snap_start;
            while index < snap_end {
                let token = &file.tokens[index];
                if token.unit_start() && token.unit_end_of_start as usize > snap_end {
                    snap_end = token.unit_end_of_start as usize;
                    changed = true;
                    break;
                }
                index += 1;
            }
            if !changed {
                let mut index = snap_start;
                while index + 1 < snap_end {
                    let token = &file.tokens[index];
                    if token.unit_end() && (token.unit_start_of_end as usize) < snap_start {
                        snap_start = token.unit_start_of_end as usize;
                        changed = true;
                        break;
                    }
                    index += 1;
                }
            }
        }
        while snap_end < total && !file.tokens[snap_end - 1].unit_end() {
            snap_end += 1;
        }
        if snap_end > total || !changed {
            return None;
        }
    }
    None
}

fn complete_ranges(
    file: &SourceFile,
    meta: &SpanMeta,
    start: usize,
    end: usize,
    scratch: &mut CompleteScratch,
) {
    scratch.ranges.clear();
    if start >= end || end > file.tokens.len() {
        return;
    }
    let len = end - start;
    // The search below is quadratic in the span length, so oversized
    // representatives are skipped; log instead of dropping them silently.
    if len > COMPLETE_RANGES_MAX_TOKENS {
        tracing::debug!(
            len,
            max = COMPLETE_RANGES_MAX_TOKENS,
            "skipping complete-span search for oversized representative"
        );
        return;
    }
    scratch.depth.clear();
    scratch.depth.push(0i32);
    for token in &file.tokens[start..end] {
        let delta = if token.bracket_open() {
            1
        } else if token.bracket_close() {
            -1
        } else {
            0
        };
        let last = scratch.depth.last().copied().unwrap_or(0);
        scratch.depth.push(last + delta);
    }
    scratch.limit.clear();
    scratch.limit.resize(len + 1, len as u32);
    scratch.stack.clear();
    for i in 0..=len {
        while let Some(&top) = scratch.stack.last() {
            if scratch.depth[i] < scratch.depth[top as usize] {
                scratch.limit[top as usize] = i as u32;
                scratch.stack.pop();
            } else {
                break;
            }
        }
        scratch.stack.push(i as u32);
    }
    for ends in scratch.ends_by_depth.values_mut() {
        ends.clear();
    }
    for (j, depth) in scratch.depth.iter().enumerate().skip(1) {
        if file.tokens[start + j - 1].unit_end() {
            scratch
                .ends_by_depth
                .entry(*depth)
                .or_default()
                .push(j as u32);
        }
    }
    for i in 0..len {
        let token = &file.tokens[start + i];
        if !token.unit_start() {
            continue;
        }
        let Some(ends) = scratch.ends_by_depth.get(&scratch.depth[i]) else {
            continue;
        };
        let cut = ends.partition_point(|&j| j as usize <= scratch.limit[i] as usize);
        let next_lower = meta.next_lower[start + i] as usize;
        let mut accepted = 0;
        for k in (0..cut).rev() {
            let j = ends[k] as usize;
            if j <= i || accepted >= 4 || token.unit_end_of_start as usize > start + j {
                break;
            }
            if next_lower <= start + j {
                break;
            }
            if is_complete_span(file, meta, start + i, start + j) {
                scratch.ranges.push((start + i, start + j));
                accepted += 1;
            }
        }
    }
    scratch
        .ranges
        .sort_by_key(|&(start, end)| std::cmp::Reverse(end - start));
    scratch.ranges.truncate(64);
}

#[derive(Default)]
struct ClusterScratch {
    span: encode::SpanScratch,
    class_representatives: Vec<u32>,
    class_sizes: Vec<u32>,
    class_lookup: FastMap<u64, Vec<u32>>,
    assignments: Vec<u32>,
    complete: CompleteScratch,
}

#[derive(Default)]
struct CompleteScratch {
    depth: Vec<i32>,
    limit: Vec<u32>,
    stack: Vec<u32>,
    ends_by_depth: FastMap<i32, Vec<u32>>,
    ranges: Vec<(usize, usize)>,
}

/// Groups the occurrences of one connected component by exact parameterized
/// fingerprint and keeps every class that meets `min_occurrences`, not just
/// the largest one: a component mixing a short clone pair with a longer one
/// would otherwise silently lose a valid clone group.
fn representative_classes(
    files: &[&SourceFile],
    occs: &[Occurrence],
    config: &Config,
    scratch: &mut ClusterScratch,
) -> Vec<(Occurrence, Vec<Occurrence>)> {
    if occs.is_empty() {
        return Vec::new();
    }
    scratch.class_representatives.clear();
    scratch.class_sizes.clear();
    scratch.class_lookup.clear();
    scratch.assignments.clear();
    for (occ_index, occ) in occs.iter().enumerate() {
        let file = files[occ.file as usize];
        let fingerprint = encode::span_fingerprint(
            &mut scratch.span,
            &file.hashes,
            occ.start as usize,
            (occ.end - occ.start) as usize,
            config.parameterize_literals,
        );
        let mut class = None;
        if let Some(candidates) = scratch.class_lookup.get(&fingerprint) {
            for &index in candidates {
                if occurrences_match(
                    files,
                    occs[scratch.class_representatives[index as usize] as usize],
                    *occ,
                    config,
                    &mut scratch.span,
                ) {
                    class = Some(index as usize);
                    break;
                }
            }
        }
        let class = match class {
            Some(index) => index,
            None => {
                let index = scratch.class_representatives.len();
                scratch.class_representatives.push(occ_index as u32);
                scratch.class_sizes.push(0);
                scratch
                    .class_lookup
                    .entry(fingerprint)
                    .or_default()
                    .push(index as u32);
                index
            }
        };
        scratch.class_sizes[class] += 1;
        scratch.assignments.push(class as u32);
    }
    let mut classes: Vec<_> = scratch
        .class_sizes
        .iter()
        .map(|&size| {
            (size as usize >= config.min_occurrences).then(|| Vec::with_capacity(size as usize))
        })
        .collect();
    for (&occ, &class) in occs.iter().zip(&scratch.assignments) {
        if let Some(group) = &mut classes[class as usize] {
            group.push(occ);
        }
    }
    classes
        .into_iter()
        .flatten()
        .map(|group| (group[0], group))
        .collect()
}

const LOGIC_MARKERS: &[&str] = &[
    "=", "==", "!=", "=>", "+", "-", "/", "%", "&&", "||", "!", ".", "?", "if", "else", "for",
    "while", "loop", "match", "return", "let", "fn", "impl", "unsafe", "await", "break",
    "continue",
];

fn meets_min_lines(file: &SourceFile, occ: &Occurrence, min_lines: usize) -> bool {
    file.line_span(occ) >= min_lines && file.code_lines(occ) >= min_lines
}

fn is_boilerplate(files: &[&SourceFile], occurrences: &[Occurrence]) -> bool {
    occurrences.iter().all(|occ| {
        let file = files[occ.file as usize];
        if file.language == LanguageId::HTML {
            return false;
        }
        !file.tokens[occ.start as usize..occ.end as usize]
            .iter()
            .any(|token| {
                if token.kind != TokenKind::Fixed.as_u8() {
                    return false;
                }
                let text = &file.text[token.start as usize..token.end as usize];
                LOGIC_MARKERS.contains(&text)
            })
    })
}

fn occurrences_match(
    files: &[&SourceFile],
    a: Occurrence,
    b: Occurrence,
    config: &Config,
    scratch: &mut encode::SpanScratch,
) -> bool {
    let len = (a.end - a.start) as usize;
    if len != (b.end - b.start) as usize {
        return false;
    }
    let file_a = a.file as usize;
    let file_b = b.file as usize;
    encode::spans_equal(
        scratch,
        &files[file_a].hashes,
        a.start as usize,
        &files[file_b].hashes,
        b.start as usize,
        len,
        config.parameterize_literals,
    )
}

fn classify_type(files: &[&SourceFile], occurrences: &[Occurrence]) -> CloneType {
    let first = &occurrences[0];
    let file_a = files[first.file as usize];
    let tokens_a = &file_a.tokens[first.start as usize..first.end as usize];
    let text_a = &file_a.text;
    for occ in &occurrences[1..] {
        let file_b = files[occ.file as usize];
        let tokens_b = &file_b.tokens[occ.start as usize..occ.end as usize];
        let text_b = &file_b.text;
        if tokens_a.len() != tokens_b.len() {
            return CloneType::Type2;
        }
        for (token_a, token_b) in tokens_a.iter().zip(tokens_b) {
            if text_a[token_a.start as usize..token_a.end as usize]
                != text_b[token_b.start as usize..token_b.end as usize]
            {
                return CloneType::Type2;
            }
        }
    }
    CloneType::Type1
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::tokenize::tokenize;

    const FN: &str = r#"
fn compute_total(items: Vec<i32>) -> i32 {
    let mut sum = 0;
    for item in items {
        sum = sum + item * item;
        if sum > 100 {
            sum = sum - 50;
        }
    }
    return sum;
}
"#;

    fn file(name: &str, source: &str) -> SourceFile {
        file_with(name, source, LanguageId::RUST)
    }

    fn file_with(name: &str, source: &str, language: LanguageId) -> SourceFile {
        SourceFile::new(
            PathBuf::from(name),
            language,
            source.to_string(),
            tokenize(source, language).unwrap(),
            None,
            0,
        )
    }

    fn occurrence_lines(group: &CloneGroup, files: &[&SourceFile]) -> Vec<(u32, u32)> {
        group
            .occurrences
            .iter()
            .map(|occ| {
                let file = files[occ.file as usize];
                (
                    file.token_line(occ.start as usize),
                    file.token_end_line(occ.end as usize - 1),
                )
            })
            .collect()
    }

    fn config() -> Config {
        Config {
            min_lines: 5,
            ..Config::default()
        }
    }

    fn fine_config() -> Config {
        Config {
            min_lines: 1,
            ..config()
        }
    }

    #[test]
    fn bucket_sort_preserves_equal_key_order_and_skips_empty_buckets() {
        let mut items = [(2, 'a'), (1, 'b'), (2, 'c'), (3, 'd'), (1, 'e'), (3, 'f')];
        sort_buckets(&mut items, &[0, 0, 3, 3, 6, 6], &|item| item.0);
        assert_eq!(
            items,
            [(1, 'b'), (2, 'a'), (2, 'c'), (1, 'e'), (3, 'd'), (3, 'f')]
        );
    }

    #[test]
    fn seed_bucket_sort_matches_tuple_order() {
        let mut seeds: Vec<_> = (0..BUCKET_SORT_MIN + 257)
            .map(|i| {
                (
                    ((i * 23 % 37) as u64) << 58,
                    (i % 11) as u32,
                    (i * 17 % 101) as u32,
                )
            })
            .collect();
        let mut expected = seeds.clone();
        expected.sort_unstable();
        sort_seeds(&mut seeds, &mut Vec::new());
        assert_eq!(seeds, expected);
    }

    #[test]
    fn detects_renamed_duplicate() {
        let a = file("a.rs", FN);
        let renamed = FN
            .replace("compute_total", "calc_sum")
            .replace("sum", "total")
            .replace("item", "value")
            .replace("items", "values");
        let b = file("b.rs", &renamed);
        let groups = detect(&[&a, &b], &config());
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.occurrences.len(), 2);
        assert_eq!(group.clone_type, CloneType::Type2);
        assert!(group.token_count >= 10);
        assert_eq!(
            (group.occurrences[0].file, group.occurrences[1].file),
            (0, 1)
        );
    }

    #[test]
    fn ignores_different_code() {
        let a = file("a.rs", FN);
        let b = file("b.rs", "fn other() -> String { \"hi\".to_string() }");
        assert!(detect(&[&a, &b], &config()).is_empty());
    }

    #[test]
    fn finds_same_file_duplicate() {
        let source = format!(
            r"{FN}
{FN}"
        );
        let f = file("a.rs", &source);
        let groups = detect(&[&f], &config());
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.occurrences.len(), 2);
        assert!(group.occurrences[0].end <= group.occurrences[1].start);
    }

    #[test]
    fn adjacent_clone_after_identifier_tail_is_reported() {
        let source = r#"fn pre() -> i32 {
    let signatures = 1;
    signatures
}

fn parameterized(previous: u32, start: usize, index: usize, tag: u64) -> u64 {
    let distance = if previous != u32::MAX && previous as usize >= start {
        (index - previous as usize) as u64
    } else {
        0
    };
    (distance & !TAG_MASK) | tag
}

fn parameterized2(previous: u32, start: usize, index: usize, tag: u64) -> u64 {
    let distance = if previous != u32::MAX && previous as usize >= start {
        (index - previous as usize) as u64
    } else {
        0
    };
    (distance & !TAG_MASK) | tag
}
"#;
        let f = file("a.rs", source);
        let groups = detect(&[&f], &config());
        assert!(
            groups
                .iter()
                .any(|group| group.token_count >= 60 && group.occurrences.len() == 2),
            "expected the two adjacent functions to be reported as a clone, got {groups:?}"
        );
    }

    #[test]
    fn keeps_every_qualifying_fingerprint_class() {
        // Two short clones (a/c) plus two longer clones (b/d) whose prefix
        // equals the short variant connect all four files into one component
        // with two fingerprint classes; both classes must be reported.
        let short = r#"fn a() {
    let x = 1;
    let y = 2;
    let z = x + y;
    println!("{z}");
}
"#;
        let long = r#"fn b() {
    let x = 1;
    let y = 2;
    let z = x + y;
    println!("{z}");
    let w = z * 2;
    println!("{w}");
}
"#;
        let short_c = r#"fn c() {
    let p = 1;
    let q = 2;
    let r = p + q;
    println!("{z}");
}
"#;
        let long_d = r#"fn d() {
    let p = 1;
    let q = 2;
    let r = p + q;
    println!("{z}");
    let s = r * 2;
    println!("{w}");
}
"#;
        let a = file("a.rs", short);
        let b = file("b.rs", long);
        let c = file("c.rs", short_c);
        let d = file("d.rs", long_d);
        let groups = detect(&[&a, &b, &c, &d], &config());
        let pair_reported = |pair: [u32; 2]| {
            groups.iter().any(|group| {
                group.occurrences.len() == 2
                    && pair.contains(&group.occurrences[0].file)
                    && pair.contains(&group.occurrences[1].file)
            })
        };
        assert!(
            pair_reported([0, 2]),
            "short clone pair missing: {groups:?}"
        );
        assert!(pair_reported([1, 3]), "long clone pair missing: {groups:?}");
    }

    #[test]
    fn min_lines_filters_small_clones() {
        let a = file("a.rs", "fn one() -> i32 { 100 + 200 }");
        let b = file("b.rs", "fn one() -> i32 { 100 + 200 }");
        let strict = Config {
            min_lines: 2,
            ..config()
        };
        assert!(detect(&[&a, &b], &strict).is_empty());
        assert_eq!(detect(&[&a, &b], &fine_config()).len(), 1);
    }

    #[test]
    fn literal_mismatch_is_not_a_clone_when_parameterization_is_disabled() {
        let a = file("a.rs", "fn one() -> i32 { 100 + 200 }");
        let b = file("b.rs", "fn two() -> i32 { 300 + 100 }");
        let strict = Config {
            parameterize_literals: false,
            ..fine_config()
        };
        assert!(detect(&[&a, &b], &strict).is_empty());
    }

    #[test]
    fn literal_parameterization_matches_renamed_literals_by_default() {
        let a = file("a.rs", "fn one() -> i32 { 100 + 200 }");
        let b = file("b.rs", "fn one() -> i32 { 100 + 300 }");
        assert_eq!(detect(&[&a, &b], &fine_config()).len(), 1);
    }

    #[test]
    fn seed_cache_respects_configuration() {
        let a = file("a.rs", "fn one() -> i32 { 100 + 200 }");
        let b = file("b.rs", "fn one() -> i32 { 100 + 300 }");
        let plain = Config {
            parameterize_literals: false,
            ..fine_config()
        };
        let parameterized = fine_config();
        assert!(detect(&[&a, &b], &plain).is_empty());
        assert_eq!(detect(&[&a, &b], &parameterized).len(), 1);
        assert!(detect(&[&a, &b], &plain).is_empty());
    }

    #[test]
    fn inconsistent_rename_is_not_a_clone() {
        let a = file("a.rs", "fn f(x: i32, y: i32) -> i32 { x + y + x }");
        let b = file("b.rs", "fn f(a: i32, b: i32) -> i32 { a + b + c }");
        assert!(detect(&[&a, &b], &fine_config()).is_empty());
    }

    fn occ(file: u32, start: u32, end: u32) -> Occurrence {
        Occurrence { file, start, end }
    }

    #[test]
    fn cover_index_matches_linear_scan_and_resets() {
        let recorded = [
            (occ(0, 10, 20), occ(0, 100, 110)),
            (occ(0, 15, 30), occ(0, 200, 210)),
        ];
        let mut cover = CoverIndex::default();
        cover.reset(64);
        cover.insert(10, 20, 100, 110);
        cover.insert(15, 30, 200, 210);
        for start_a in 0..64u32 {
            for start_b in 0..256u32 {
                let expected = recorded.iter().any(|(a, b)| {
                    a.start <= start_a && start_a < a.end && b.start <= start_b && start_b < b.end
                });
                assert_eq!(cover.covers(start_a, start_b), expected);
            }
        }
        cover.reset(8);
        assert!(!cover.covers(7, 100));
        cover.insert(2, 4, 100, 110);
        assert!(cover.covers(2, 100));
        assert!(cover.covers(3, 105));
        assert!(!cover.covers(4, 100));
        cover.reset(64);
        assert!(!cover.covers(2, 100));
        assert!(!cover.covers(19, 105));
    }

    #[test]
    fn aligned_matches_merge() {
        let merged = chain_merge(vec![
            (occ(0, 0, 10), occ(0, 20, 30)),
            (occ(0, 10, 20), occ(0, 30, 40)),
        ]);
        assert_eq!(merged, vec![(occ(0, 0, 20), occ(0, 20, 40))]);
    }

    #[test]
    fn drifted_alignments_do_not_merge() {
        let merged = chain_merge(vec![
            (occ(0, 0, 10), occ(0, 20, 30)),
            (occ(0, 8, 18), occ(0, 20, 30)),
        ]);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn cluster_drops_glued_occurrences() {
        let f = file("a.rs", "let a = b; let a = b; let c = d; let e = f;");
        let files: Vec<&SourceFile> = vec![&f];
        let cfg = Config {
            min_lines: 1,
            min_occurrences: 2,
            ..Config::default()
        };
        let matches = vec![
            (occ(0, 0, 5), occ(0, 5, 10)),
            (occ(0, 0, 5), occ(0, 10, 17)),
        ];
        let groups = cluster(&files, matches, Vec::new(), &cfg, true);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].occurrences.len(), 2);
        assert_eq!(groups[0].token_count, 5);
    }

    #[test]
    fn representative_classes_keep_every_qualifying_class() {
        let f = file(
            "a.rs",
            "let alpha = 1; let gamma = 2; let alpha = 1; let gamma = 2;",
        );
        let files: Vec<&SourceFile> = vec![&f];
        let occs = vec![occ(0, 0, 5), occ(0, 5, 10), occ(0, 10, 15), occ(0, 15, 20)];
        let cfg = Config {
            min_lines: 1,
            parameterize_literals: false,
            ..Config::default()
        };
        let mut scratch = ClusterScratch::default();
        let classes = representative_classes(&files, &occs, &cfg, &mut scratch);
        let representatives: Vec<Occurrence> = classes
            .iter()
            .map(|(representative, _)| *representative)
            .collect();
        let merged: Vec<Vec<Occurrence>> = classes.into_iter().map(|(_, merged)| merged).collect();
        assert_eq!(representatives, vec![occ(0, 0, 5), occ(0, 5, 10)]);
        assert_eq!(
            merged,
            vec![
                vec![occ(0, 0, 5), occ(0, 10, 15)],
                vec![occ(0, 5, 10), occ(0, 15, 20)],
            ]
        );
    }

    #[test]
    fn partial_statements_are_not_reported() {
        let a = file(
            "a.rs",
            r#"fn alpha(items: Vec<i32>) -> i32 {
    let total = first(items) + second(items) + third(items);
    total
}"#,
        );
        let b = file(
            "b.rs",
            r#"fn beta(items: Vec<i32>) -> i32 {
    let total = first(items) + second(items) * fourth(items);
    total
}"#,
        );
        assert!(detect(&[&a, &b], &fine_config()).is_empty());
    }

    #[test]
    fn complete_units_are_reported() {
        let a = file(
            "a.rs",
            r#"fn alpha(items: Vec<i32>) -> i32 {
    let total = first(items) + second(items) + third(items);
    total + 1
}"#,
        );
        let b = file(
            "b.rs",
            r#"fn beta(items: Vec<i32>) -> i32 {
    let total = first(items) + second(items) + third(items);
    total + 2
}"#,
        );
        let config = Config {
            parameterize_literals: false,
            ..fine_config()
        };
        let groups = detect(&[&a, &b], &config);
        assert_eq!(groups.len(), 1);
        assert_eq!(
            occurrence_lines(&groups[0], &[&a, &b]),
            vec![(2, 2), (2, 2)]
        );
    }

    #[test]
    fn default_threshold_reports_medium_statements() {
        let a = file(
            "a.rs",
            r#"fn alpha(index: &Index, params: &Params) -> Result<i32, Error> {
    let total = compute_first(index.root())
        .and_then(|value| compute_second(value))
        .and_then(|value| compute_third(value))
        .and_then(|value| compute_fourth(value))
        .and_then(|value| compute_fifth(value))
        .and_then(|value| compute_sixth(value))
        .unwrap_or_default();
    Ok(total + 1)
}"#,
        );
        let b = file(
            "b.rs",
            r#"fn beta(index: &Index, params: &Params) -> Result<i32, Error> {
    let total = compute_first(index.root())
        .and_then(|value| compute_second(value))
        .and_then(|value| compute_third(value))
        .and_then(|value| compute_fourth(value))
        .and_then(|value| compute_fifth(value))
        .and_then(|value| compute_sixth(value))
        .unwrap_or_default();
    Ok(total + 2)
}"#,
        );
        let config = Config {
            parameterize_literals: false,
            ..Config::default()
        };
        let groups = detect(&[&a, &b], &config);
        assert_eq!(groups.len(), 1);
        assert!(groups[0].token_count >= 40);
        assert_eq!(
            occurrence_lines(&groups[0], &[&a, &b]),
            vec![(2, 8), (2, 8)]
        );
    }

    #[test]
    fn statement_runs_are_split_into_units() {
        let a = file(
            "a.rs",
            r#"fn alpha() {
    let first = compute_one(alpha_input, beta_input, gamma_input);
    let second = compute_two(alpha_input, beta_input) + extra_value;
    let marker = 1;
}"#,
        );
        let b = file(
            "b.rs",
            r#"fn beta() {
    let first = compute_one(alpha_input, beta_input, gamma_input);
    let second = compute_two(alpha_input, beta_input) + extra_value;
    let marker = 2;
}"#,
        );
        let config = Config {
            parameterize_literals: false,
            ..fine_config()
        };
        let groups = detect(&[&a, &b], &config);
        assert_eq!(groups.len(), 2);
        let mut lines: Vec<(u32, u32)> = groups
            .iter()
            .map(|group| {
                assert_eq!(group.occurrences.len(), 2);
                let f = if group.occurrences[0].file == 0 {
                    &a
                } else {
                    &b
                };
                (
                    f.token_line(group.occurrences[0].start as usize),
                    f.token_end_line(group.occurrences[0].end as usize - 1),
                )
            })
            .collect();
        lines.sort();
        assert_eq!(lines, vec![(2, 2), (3, 3)]);
    }

    #[test]
    fn nested_clones_are_reported_separately() {
        let a = file(
            "a.rs",
            r#"fn outer_one(input: &[i32], scale: i32) -> i32 {
    let adjusted = input.iter().map(|value| value * scale).collect::<Vec<i32>>();
    adjusted.iter().sum()
}
"#,
        );
        let b = file(
            "b.rs",
            r#"fn outer_two(input: &[i32], scale: i32) -> i32 {
    let adjusted = input.iter().map(|value| value * scale).collect::<Vec<i32>>();
    adjusted.iter().sum()
}
"#,
        );
        let c = file(
            "c.rs",
            r#"fn unrelated(input: &[i32], scale: i32) -> usize {
    let adjusted = input.iter().map(|value| value * scale).collect::<Vec<i32>>();
    adjusted.len()
}
"#,
        );
        let groups = detect(&[&a, &b, &c], &fine_config());
        assert_eq!(groups.len(), 2);
        let outer = groups
            .iter()
            .find(|group| group.occurrences.len() == 2)
            .expect("outer function clone");
        let inner = groups
            .iter()
            .find(|group| group.occurrences.len() == 3)
            .expect("inner statement clone");
        assert!(inner.token_count < outer.token_count);
        for occ in &inner.occurrences {
            if let Some(outer_occ) = outer
                .occurrences
                .iter()
                .find(|outer| outer.file == occ.file)
            {
                assert!(outer_occ.start <= occ.start && occ.end <= outer_occ.end);
            }
        }
    }

    #[test]
    fn python_multi_line_statement_is_a_semantic_unit() {
        let a = file_with(
            "a.py",
            r#"def alpha():
    total = compute(
        first,
        second,
        third,
        fourth,
    )
    return total
"#,
            LanguageId::PYTHON,
        );
        let b = file_with(
            "b.py",
            r#"def beta():
    total = compute(
        first,
        second,
        third,
        fourth,
    )
    return total + 1
"#,
            LanguageId::PYTHON,
        );
        let groups = detect(&[&a, &b], &config());
        assert_eq!(groups.len(), 1);
        assert_eq!(
            occurrence_lines(&groups[0], &[&a, &b]),
            vec![(2, 7), (2, 7)]
        );
    }

    #[test]
    fn javascript_multi_line_statement_is_a_semantic_unit() {
        let a = file_with(
            "a.js",
            r#"function alpha() {
    const total = compute(
        first,
        second,
        third,
        fourth,
    );
    return total;
}
"#,
            LanguageId::JAVASCRIPT,
        );
        let b = file_with(
            "b.js",
            r#"function beta() {
    const total = compute(
        first,
        second,
        third,
        fourth,
    );
    return total + 1;
}
"#,
            LanguageId::JAVASCRIPT,
        );
        let groups = detect(&[&a, &b], &config());
        assert_eq!(groups.len(), 1);
        assert_eq!(
            occurrence_lines(&groups[0], &[&a, &b]),
            vec![(2, 7), (2, 7)]
        );
    }

    #[test]
    fn import_blocks_are_not_reported() {
        let rust_uses = "use core;\nuse rand::Rng;\nuse rand::distributions::{IndependentSample, Range};\nuse std;\nuse std::fs::File;\nuse std::io::BufRead;\nuse std::io::BufReader;\nuse std::io::prelude::*;\n";
        let a = file(
            "a.rs",
            &format!(
                "{rust_uses}use std::path::PathBuf;\n\nfn main() {{\n    println!(\"Hello, world!\");\n}}\n"
            ),
        );
        let b = file(
            "b.rs",
            &format!(
                "{rust_uses}use std::path::Path;\n\nfn main() {{\n    println!(\"Hello, world!\");\n}}\n"
            ),
        );
        assert!(detect(&[&a, &b], &Config::default()).is_empty());
        assert!(detect(&[&a, &b], &config()).is_empty());

        let three = Config {
            min_lines: 3,
            ..Config::default()
        };
        let groups = detect(&[&a, &b], &three);
        assert_eq!(groups.len(), 1);
        assert_eq!(
            occurrence_lines(&groups[0], &[&a, &b]),
            vec![(11, 13), (11, 13)]
        );

        let a_with_fn = file("a.rs", &format!("{rust_uses}use std::path::PathBuf;\n{FN}"));
        let b_with_fn = file("b.rs", &format!("{rust_uses}use std::path::Path;\n{FN}"));
        let fn_groups = detect(&[&a_with_fn, &b_with_fn], &Config::default());
        assert_eq!(fn_groups.len(), 1);
        assert_eq!(
            occurrence_lines(&fn_groups[0], &[&a_with_fn, &b_with_fn]),
            vec![(11, 20), (11, 20)]
        );
    }

    #[test]
    fn local_imports_inside_function_or_module_do_not_inflate_clone_lines() {
        let uses = "    use core;\n    use rand::Rng;\n    use std::fs::File;\n    use std::io::BufRead;\n    use std::io::BufReader;\n    use std::io::prelude::*;\n";
        let fn_a = file(
            "a.rs",
            &format!(
                "fn main() {{\n{uses}    use std::path::PathBuf;\n    println!(\"Hello, world!\");\n}}\n"
            ),
        );
        let fn_b = file(
            "b.rs",
            &format!(
                "fn main() {{\n{uses}    use std::path::Path;\n    println!(\"Hello, world!\");\n}}\n"
            ),
        );
        assert!(detect(&[&fn_a, &fn_b], &Config::default()).is_empty());

        let mod_a = file(
            "a.rs",
            &format!(
                "mod inner {{\n{uses}    use std::path::PathBuf;\n    fn main() {{\n        println!(\"Hello, world!\");\n    }}\n}}\n"
            ),
        );
        let mod_b = file(
            "b.rs",
            &format!(
                "mod inner {{\n{uses}    use std::path::Path;\n    fn main() {{\n        println!(\"Hello, world!\");\n    }}\n}}\n"
            ),
        );
        assert!(detect(&[&mod_a, &mod_b], &Config::default()).is_empty());
    }

    #[test]
    fn imports_are_ignored_across_languages() {
        let py_a = file_with(
            "a.py",
            "from my_pkg.sub_pkg import (\n    Alpha,\n    Beta,\n    Gamma,\n    Delta,\n    Epsilon,\n    Zeta,\n)\n\ndef main():\n    print(\"hi\")\n",
            LanguageId::PYTHON,
        );
        let py_b = file_with(
            "b.py",
            "from other_pkg.sub_pkg import (\n    One,\n    Two,\n    Three,\n    Four,\n    Five,\n    Six,\n)\n\ndef main():\n    print(\"hi\")\n",
            LanguageId::PYTHON,
        );
        assert!(detect(&[&py_a, &py_b], &config()).is_empty());

        let ts_a = file_with(
            "a.ts",
            "import { a } from './a';\nimport { b } from './b';\nimport { c } from './c';\nimport { d } from './d';\nimport { e } from './e';\nimport { f } from './f';\nimport g = Ns.G;\n\nfunction main() {\n    console.log('hi');\n}\n",
            LanguageId::TYPESCRIPT,
        );
        let ts_b = file_with(
            "b.ts",
            "import { a } from './a';\nimport { b } from './b';\nimport { c } from './c';\nimport { d } from './d';\nimport { e } from './e';\nimport { f } from './f';\nimport h = Ns.H;\n\nfunction main() {\n    console.log('hi');\n}\n",
            LanguageId::TYPESCRIPT,
        );
        assert!(detect(&[&ts_a, &ts_b], &config()).is_empty());

        let reexport_a = file_with(
            "a.ts",
            "export {\n    Alpha,\n    Beta,\n    Gamma,\n    Delta,\n    Epsilon,\n} from \".\";\n",
            LanguageId::TYPESCRIPT,
        );
        let reexport_b = file_with(
            "b.ts",
            "export {\n    One,\n    Two,\n    Three,\n    Four,\n    Five,\n} from \".\";\n",
            LanguageId::TYPESCRIPT,
        );
        assert!(detect(&[&reexport_a, &reexport_b], &config()).is_empty());

        let cpp_a = file_with(
            "a.cpp",
            "#include <algorithm>\n#include <array>\n#include <cstdio>\n#include <iostream>\n#include <map>\n#include <string>\n#include <vector>\nusing std::vector;\n\nint main() {\n    return 0;\n}\n",
            LanguageId::CPP,
        );
        let cpp_b = file_with(
            "b.cpp",
            "#include <algorithm>\n#include <array>\n#include <cstdio>\n#include <iostream>\n#include <map>\n#include <string>\n#include <list>\nusing std::list;\n\nint main() {\n    return 0;\n}\n",
            LanguageId::CPP,
        );
        assert!(detect(&[&cpp_a, &cpp_b], &config()).is_empty());
    }

    #[test]
    fn js_using_resource_declaration_is_still_detected() {
        let js_a = file_with(
            "a.js",
            "function work(path) {\n    using handle = openFile(path);\n    const first = handle.read();\n    const second = first + 1;\n    return second * 2;\n}\n",
            LanguageId::JAVASCRIPT,
        );
        let js_b = file_with(
            "b.js",
            "function run(target) {\n    using file = openFile(target);\n    const a = file.read();\n    const b = a + 1;\n    return b * 2;\n}\n",
            LanguageId::JAVASCRIPT,
        );
        assert_eq!(detect(&[&js_a, &js_b], &config()).len(), 1);
    }

    #[test]
    fn file_root_does_not_merge_boilerplate_and_small_function() {
        let a = file(
            "a.rs",
            "pub struct Alpha {\n    pub f1: i32,\n    pub f2: i32,\n    pub f3: i32,\n    pub f4: i32,\n    pub f5: i32,\n}\n\nfn main() {\n    println!(\"hi\");\n}\n",
        );
        let b = file(
            "b.rs",
            "pub struct Beta {\n    pub x1: i32,\n    pub x2: i32,\n    pub x3: i32,\n    pub x4: i32,\n    pub x5: i32,\n}\n\nfn main() {\n    println!(\"hi\");\n}\n",
        );
        assert!(detect(&[&a, &b], &Config::default()).is_empty());
    }

    #[test]
    fn pure_declarations_are_not_reported() {
        let a = file(
            "a.rs",
            "pub struct Alpha { pub first: i32, pub second: i32, pub third: i32 }",
        );
        let b = file(
            "b.rs",
            "pub struct Beta { pub left: i32, pub right: i32, pub extra: i32 }",
        );
        assert!(detect(&[&a, &b], &config()).is_empty());
        assert!(detect(&[&a, &b], &fine_config()).is_empty());
    }

    #[test]
    fn boilerplate_filter_can_be_disabled() {
        let a = file(
            "a.rs",
            "pub struct Alpha { pub first: i32, pub second: i32, pub third: i32 }",
        );
        let b = file(
            "b.rs",
            "pub struct Beta { pub left: i32, pub right: i32, pub extra: i32 }",
        );
        let cfg = Config {
            filter_boilerplate: false,
            ..fine_config()
        };
        assert_eq!(detect(&[&a, &b], &cfg).len(), 1);
    }

    #[test]
    fn html_elements_without_attributes_are_detected() {
        let a = file_with(
            "a.html",
            r#"<article>
    <header>
        <h2>Release Notes</h2>
        <p>Summary of changes</p>
    </header>
    <ul>
        <li>First item</li>
        <li>Second item</li>
    </ul>
</article>
"#,
            LanguageId::HTML,
        );
        let b = file_with(
            "b.html",
            r#"<article>
    <header>
        <h2>Migration Guide</h2>
        <p>Overview of steps</p>
    </header>
    <ul>
        <li>Step one</li>
        <li>Step two</li>
    </ul>
</article>
"#,
            LanguageId::HTML,
        );
        let groups = detect(&[&a, &b], &Config::default());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].clone_type, CloneType::Type2);
        assert_eq!(
            occurrence_lines(&groups[0], &[&a, &b]),
            vec![(1, 10), (1, 10)]
        );
    }

    #[test]
    fn html_different_tags_are_not_clones() {
        let a = file_with(
            "a.html",
            r#"<form action="/login" method="post">
    <fieldset name="credentials">
        <legend>Sign In</legend>
        <label for="email">Email</label>
        <input id="email" type="email" />
        <button type="submit">Continue</button>
    </fieldset>
</form>
"#,
            LanguageId::HTML,
        );
        let b = file_with(
            "b.html",
            r#"<nav class="primary" role="navigation">
    <div data-group="links">
        <h2>Explore</h2>
        <a href="/docs">Docs</a>
        <img src="/logo.png" alt="Logo" />
        <span class="badge">New</span>
    </div>
</nav>
"#,
            LanguageId::HTML,
        );
        assert!(detect(&[&a, &b], &config()).is_empty());
    }

    #[test]
    fn html_script_blocks_require_matching_raw_text() {
        let a = file_with(
            "a.html",
            r##"<script type="module" defer>
    const total = items.reduce((acc, item) => acc + item.price, 0);
    const tax = total * 0.1;
    const grand = total + tax;
    document.querySelector("#total").textContent = String(grand);
    window.dispatchEvent(new CustomEvent("ready"));
</script>
"##,
            LanguageId::HTML,
        );
        let b = file_with(
            "b.html",
            r##"<script type="module" defer>
    const names = users.map((user) => user.name.trim());
    const unique = new Set(names);
    const list = Array.from(unique).sort();
    document.querySelector("#users").textContent = list.join(", ");
    console.info("loaded", list.length);
</script>
"##,
            LanguageId::HTML,
        );
        assert!(detect(&[&a, &b], &config()).is_empty());

        let c = file_with("c.html", a.text.as_str(), LanguageId::HTML);
        let groups = detect(&[&a, &c], &config());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].clone_type, CloneType::Type1);
    }

    #[test]
    fn html_doctype_and_literal_parameterization() {
        let a = file_with(
            "a.html",
            r#"<!DOCTYPE html>
<!-- user panel -->
<section class="user-card" data-id="alice">
    <header class="card-header">
        <h2>Alice</h2>
        <span class="role">Admin</span>
    </header>
    <p>Account summary</p>
    <a class="btn" href="/users/alice">Edit</a>
</section>
"#,
            LanguageId::HTML,
        );
        let b = file_with(
            "b.html",
            r#"<!DOCTYPE html>
<!-- product panel -->
<section class="product-card" data-id="widget">
    <header class="card-header">
        <h2>Widget</h2>
        <span class="role">Hardware</span>
    </header>
    <p>Catalog summary</p>
    <a class="btn" href="/products/widget">View</a>
</section>
"#,
            LanguageId::HTML,
        );
        let c = file_with(
            "c.html",
            r#"<!DOCTYPE html>
<section class="user-card" data-id="alice">
  <!-- reformatted copy -->
  <header class="card-header">
    <h2>Alice</h2>
    <span class="role">Admin</span>
  </header>
  <p>Account summary</p>
  <a class="btn" href="/users/alice">Edit</a>
</section>
"#,
            LanguageId::HTML,
        );
        let groups = detect(&[&a, &b], &Config::default());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].clone_type, CloneType::Type2);
        assert_eq!(
            occurrence_lines(&groups[0], &[&a, &b]),
            vec![(3, 10), (3, 10)]
        );

        let strict = Config {
            parameterize_literals: false,
            ..Config::default()
        };
        assert!(detect(&[&a, &b], &strict).is_empty());

        let exact_groups = detect(&[&a, &c], &strict);
        assert_eq!(exact_groups.len(), 1);
        assert_eq!(exact_groups[0].clone_type, CloneType::Type1);
    }

    #[test]
    fn self_overlapping_occurrences_are_dropped() {
        let kept = drop_self_overlapping(vec![occ(0, 10, 30), occ(0, 0, 20), occ(1, 0, 5)]);
        assert_eq!(kept, vec![occ(0, 0, 20), occ(1, 0, 5)]);
    }

    #[test]
    fn types_filter_applies_before_max_groups_truncation() {
        let a = file("a.rs", FN);
        let b = file("b.rs", FN);
        let short = "fn g() -> i32 { let x = 1; let y = 2; let z = x + y; z }\n";
        let renamed = "fn h() -> i32 { let p = 1; let q = 2; let r = p + q; r }\n";
        let c = file("c.rs", short);
        let d = file("d.rs", renamed);
        let cfg = Config {
            max_groups: Some(1),
            types: Some(vec![CloneType::Type2]),
            ..fine_config()
        };
        let groups = detect(&[&a, &b, &c, &d], &cfg);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].clone_type, CloneType::Type2);
        let files: Vec<u32> = groups[0].occurrences.iter().map(|o| o.file).collect();
        assert_eq!(files, vec![2, 3]);
    }

    #[test]
    fn region_signature_filter_keeps_overlapping_groups() {
        let a = file("a.rs", FN);
        let renamed = FN
            .replace("compute_total", "calc_sum")
            .replace("sum", "total")
            .replace("item", "value")
            .replace("items", "values");
        let b = file("b.rs", &renamed);
        let cfg = config();
        let full = detect(&[&a, &b], &cfg);
        assert!(!full.is_empty());

        let start = a
            .tokens
            .partition_point(|token| (token.start as usize) < a.line_offset(2));
        let end = a
            .tokens
            .partition_point(|token| (token.start as usize) < a.line_offset(3));
        let allowed = span_window_signatures(&a, start, end, &cfg);
        let filtered = detect_filtered(&[&a, &b], &cfg, Some(&allowed));

        for group in &full {
            let overlaps = group
                .occurrences
                .iter()
                .any(|occ| occ.file == 0 && occ.start < end as u32 && occ.end > start as u32);
            if overlaps {
                assert!(
                    filtered
                        .iter()
                        .any(|candidate| candidate.occurrences == group.occurrences),
                    "region filter dropped {group:?}"
                );
            }
        }
    }

    #[test]
    fn span_detection_limits_groups_after_keeping_only_target_groups() {
        let big = r#"
fn big_total(items: Vec<i32>, scale: i32) -> i32 {
    let mut sum = 0;
    for item in items {
        sum = sum + item * item;
        if sum > 100 {
            sum = sum - 50;
        }
    }
    sum = sum * scale;
    sum = sum + scale * 2;
    sum = sum - scale / 3;
    sum = sum + scale % 7;
    return sum;
}
"#;
        let a = file("a.rs", FN);
        let b = file("b.rs", big);
        let c = file("c.rs", &big.replace("big_total", "other_total"));
        let files = [&a, &b, &c];
        let cfg = Config {
            max_groups: Some(1),
            ..config()
        };
        let allowed = span_window_signatures(&a, 0, a.tokens.len(), &cfg);
        let unlimited = detect_filtered(&files, &config(), Some(&allowed));
        assert!(unlimited[0].occurrences.iter().all(|o| o.file != 0));
        let groups = detect_in_spans(&files, &[(0, 0, a.tokens.len())], &cfg);
        assert_eq!(groups.len(), 1);
        assert!(groups[0].occurrences.iter().any(|o| o.file == 0));
    }

    #[test]
    fn code_copied_more_than_max_bucket_times_is_reported() {
        let copies: Vec<SourceFile> = (0..40)
            .map(|index| {
                let renamed = FN
                    .replace("compute_total", &format!("total_{index}"))
                    .replace("sum", &format!("acc_{index}"));
                file(&format!("copy{index}.rs"), &renamed)
            })
            .collect();
        let files: Vec<&SourceFile> = copies.iter().collect();
        let cfg = config();
        assert!(files.len() > cfg.max_bucket);
        let groups = detect(&files, &cfg);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].occurrences.len(), files.len());
        assert_eq!(groups[0].clone_type, CloneType::Type2);
        let targeted = detect_in_spans(&files, &[(7, 0, files[7].tokens.len())], &cfg);
        assert_eq!(targeted.len(), 1);
        assert_eq!(targeted[0].occurrences.len(), files.len());
    }

    #[test]
    fn widely_copied_code_is_reported_when_its_continuations_split() {
        let trailers = [
            "fn trailer_a() -> i32 {\n    let left = 1;\n    left + 2\n}\n",
            "fn trailer_b(flag: bool) -> bool {\n    !flag && true\n}\n",
        ];
        let copies: Vec<SourceFile> = (0..40)
            .map(|index| {
                file(
                    &format!("copy{index}.rs"),
                    &format!("{FN}{}", trailers[index % 2]),
                )
            })
            .collect();
        let files: Vec<&SourceFile> = copies.iter().collect();
        let groups = detect(&files, &config());
        let sizes: Vec<usize> = groups.iter().map(|group| group.occurrences.len()).collect();
        assert!(sizes.contains(&files.len()), "{sizes:?}");
    }

    #[test]
    fn widely_copied_code_survives_a_near_match_first_member() {
        let body: String = (0..15)
            .map(|step| format!("    sum = sum + {step};\n"))
            .collect();
        let function = |tail: &str| {
            format!(
                "fn f(a: i32, b: i32) -> i32 {{\n    let mut sum = a + b;\n{body}    sum + {tail}\n}}\n"
            )
        };
        let copies: Vec<SourceFile> = std::iter::once(file("copy00.rs", &function("a")))
            .chain((1..40).map(|index| file(&format!("copy{index:02}.rs"), &function("b"))))
            .collect();
        let files: Vec<&SourceFile> = copies.iter().collect();
        let groups = detect(&files, &config());
        let sizes: Vec<usize> = groups.iter().map(|group| group.occurrences.len()).collect();
        assert!(sizes.contains(&39), "{sizes:?}");
    }

    fn long_python_sum() -> String {
        let terms: String = (0..127).map(|i| format!("        + {i}\n")).collect();
        format!("def f(x, y):\n    return (\n        x\n{terms}        + y\n    )\n")
    }

    #[test]
    fn long_copies_are_independent_of_near_match_order() {
        let source = long_python_sum();
        let near = file_with("near.py", &source.replace("+ y", "+ x"), LanguageId::PYTHON);
        let config = Config::default();
        let copies: Vec<_> = (0..=config.max_bucket)
            .map(|i| file_with(&format!("b{i}.py"), &source, LanguageId::PYTHON))
            .collect();
        let mut files: Vec<_> = copies.iter().collect();
        files.push(&near);
        for _ in 0..2 {
            let target = 1;
            let middle = files[target].tokens.len() / 2;
            for groups in [
                detect(&files, &config),
                detect_in_spans(&files, &[(target, middle, middle + 1)], &config),
            ] {
                let whole = groups
                    .iter()
                    .find(|g| g.token_count == copies[0].tokens.len())
                    .expect("whole-function clone");
                assert_eq!(whole.clone_type, CloneType::Type1);
                assert_eq!(whole.occurrences.len(), copies.len());
                assert!(
                    whole
                        .occurrences
                        .iter()
                        .all(|o| files[o.file as usize].path != near.path)
                );
            }
            files.rotate_right(1);
        }
    }

    #[test]
    fn long_renamed_copies_form_one_group_across_different_surrounding_code() {
        let contexts = [
            ("import os\n", "print(3)\n"),
            ("while False:\n    break\n", "class C:\n    pass\n"),
            ("if True:\n    pass\n", "import sys\n"),
        ];
        let source = long_python_sum();
        let count = file_with("f.py", &source, LanguageId::PYTHON).tokens.len();
        let mut copies = Vec::new();
        for i in 0..38 {
            let (prefix, suffix) = contexts[i % 3];
            let mut function = source
                .replace('x', &format!("x{i}"))
                .replace('y', &format!("y{i}"));
            if matches!(i, 0 | 7 | 37) {
                function = function.replace(&format!("+ y{i}"), &format!("+ x{i}"));
            }
            copies.push(file_with(
                &format!("f{i}.py"),
                &format!("{prefix}{function}{suffix}"),
                LanguageId::PYTHON,
            ));
        }
        let files: Vec<_> = copies.iter().collect();
        let config = Config::default();
        let middle = count / 2;
        for groups in [
            detect(&files, &config),
            detect_in_spans(&files, &[(18, middle, middle + 1)], &config),
        ] {
            let whole = groups
                .iter()
                .find(|g| g.token_count == count && g.occurrences.len() == 35)
                .expect("all 35 copies of the function");
            assert_eq!(whole.clone_type, CloneType::Type2);
            assert!(
                whole
                    .occurrences
                    .iter()
                    .all(|o| !matches!(o.file, 0 | 7 | 37))
            );
        }
    }
}
