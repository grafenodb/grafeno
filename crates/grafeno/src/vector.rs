//! Vector index: HNSW (Malkov & Yashunin, 2016) stored in redb tables.
//!
//! Vectors are normalized on insert, so the distance is `1 - dot product`
//! (cosine). Each namespace has its own graph and a fixed dimension, set by
//! its first vector.
//!
//! A node's level is derived from its id (the random bits of a UUID v7), so it
//! never has to be stored and the entry point can always be recomputed.
//!
//! Each vector is also kept quantized to one signed byte per dimension
//! (`VECTORS_Q8`, a quarter of the bytes). Searches walk the graph with the
//! quantized vectors, computing distances straight from the stored bytes,
//! then rescore the `ef` best candidates with the exact vectors and keep the
//! best `limit`; inserts build the graph with the exact ones. Inserts and
//! removes in one write transaction share a [`Cache`] of decoded vectors and
//! link lists, updated by every write, so batch inserts do not read the same
//! entries from redb over and over.
//!
//! Since 16.7 a graph is a *space*: the namespace's node embeddings (the
//! space named as the namespace), or a named vector index (`ns\0index`),
//! each with its own similarity (cosine, dot product or Euclidean), `m` and
//! `ef_construction`, kept in its metadata. Only cosine spaces normalize
//! their vectors. A search can take a filter, applied while the graph is
//! walked: nodes that fail it are stepped through but not kept, so a
//! selective filter still finds `limit` results.
//!
//! A vector written in a transaction is stored at once and joins the graph
//! when the transaction commits ([`flush`]). With several new vectors in a
//! space, the expensive part of each insert, the search for its neighbors,
//! runs on a read snapshot of what the transaction started from, on several
//! threads, against the snapshot's graph and the other new vectors; the
//! writer then only writes the link lists, and works out again the few that
//! changed since the snapshot. The result depends on the vectors and their
//! order alone, so every member of a cluster that applies the same entry
//! builds the same graph.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

use grafeno_core::{Error, NodeId, Result};
use redb::{ReadableTable, WriteTransaction};
use serde::{Deserialize, Serialize};

use crate::Hit;
use crate::store::{
    HNSW_LINKS, LinkKey, RecordKey, VECTOR_META, VECTORS, VECTORS_Q8, decode, encode, storage,
};

/// Links per node on layers above 0, by default.
pub const DEFAULT_M: usize = 16;
/// Candidates while inserting, by default.
pub const DEFAULT_EF_CONSTRUCTION: usize = 100;
/// The search that finds new neighbors for the neighbors of a removed node.
const REPAIR_EF: usize = 16;
const MAX_LEVEL: u8 = 16;
/// The memory, by default, of the vectors and link lists a write
/// transaction keeps decoded (see [`crate::OpenOptions`]); past it the
/// cache starts over, which bounds very large write transactions.
pub const DEFAULT_VECTOR_CACHE: usize = 32 * 1024 * 1024;

/// A hasher for the node ids and numbers of the vector graph's maps and
/// sets, where hashing was a tenth of an insert's time with the standard
/// one. Its seed is random per process: ids may be chosen by clients, and
/// they cannot aim at its collisions without knowing it.
#[derive(Clone, Copy)]
pub(crate) struct IdHash {
    seed: u64,
}

impl Default for IdHash {
    fn default() -> Self {
        static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let seed = *SEED.get_or_init(|| {
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = std::hash::RandomState::new().build_hasher();
            hasher.write_u64(0x5EED);
            hasher.finish() | 1
        });
        Self { seed }
    }
}

impl std::hash::BuildHasher for IdHash {
    type Hasher = IdHasher;

    fn build_hasher(&self) -> IdHasher {
        IdHasher { state: self.seed }
    }
}

/// [`IdHash`]'s hasher: each word folded in with a multiply, finished
/// with a full mix so that every bit counts in the top bits a table uses.
pub(crate) struct IdHasher {
    state: u64,
}

impl IdHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.state = (self.state.rotate_left(23) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl std::hash::Hasher for IdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.add(u64::from(value));
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.add(u64::from(value));
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    #[inline]
    fn write_u128(&mut self, value: u128) {
        self.add(value as u64);
        self.add((value >> 64) as u64);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        let mut x = self.state;
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }
}

/// A map keyed by node ids or numbers, with [`IdHash`].
pub(crate) type IdMap<K, V> = HashMap<K, V, IdHash>;
/// A set of node ids or numbers, with [`IdHash`].
pub(crate) type IdSet<K> = HashSet<K, IdHash>;

/// How close two vectors are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Similarity {
    /// The angle between them: vectors are normalized; the score is the
    /// cosine, from -1 to 1.
    #[default]
    Cosine,
    /// Their dot product, unnormalized: the score is the product.
    Dot,
    /// Their straight-line distance `d`: the score is `1 / (1 + d)`.
    Euclidean,
}

impl Similarity {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "cosine" => Similarity::Cosine,
            "dot" | "dot_product" | "inner" => Similarity::Dot,
            "euclidean" | "l2" => Similarity::Euclidean,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Similarity::Cosine => "cosine",
            Similarity::Dot => "dot",
            Similarity::Euclidean => "euclidean",
        }
    }

    /// Smaller is closer.
    fn distance(self, a: &[f32], b: &[f32]) -> f32 {
        match self {
            Similarity::Cosine => 1.0 - dot(a, b),
            Similarity::Dot => -dot(a, b),
            Similarity::Euclidean => squared_l2(a, b),
        }
    }

    /// A distance as the score a search reports (larger is closer).
    fn score(self, distance: f32) -> f32 {
        match self {
            Similarity::Cosine => 1.0 - distance,
            Similarity::Dot => -distance,
            Similarity::Euclidean => 1.0 / (1.0 + distance.max(0.0).sqrt()),
        }
    }

    /// The vector as stored: normalized for cosine.
    fn prepare(self, vector: &[f32]) -> Result<Vec<f32>> {
        match self {
            Similarity::Cosine => normalize(vector),
            _ if vector.iter().any(|value| !value.is_finite()) => {
                Err(Error::Invalid("vector values must be finite".into()))
            }
            _ => Ok(vector.to_vec()),
        }
    }
}

/// The parameters of a space, fixed when it is created.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Params {
    pub similarity: Similarity,
    pub m: usize,
    pub ef_construction: usize,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            similarity: Similarity::Cosine,
            m: DEFAULT_M,
            ef_construction: DEFAULT_EF_CONSTRUCTION,
        }
    }
}

fn default_m() -> usize {
    DEFAULT_M
}

fn default_ef_construction() -> usize {
    DEFAULT_EF_CONSTRUCTION
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct VectorMeta {
    dimension: usize,
    count: u64,
    entry: Option<NodeId>,
    #[serde(default)]
    similarity: Similarity,
    #[serde(default = "default_m")]
    m: usize,
    #[serde(default = "default_ef_construction")]
    ef_construction: usize,
    /// Vectors removed or replaced since the graph was built (or last
    /// compacted): each leaves its neighbors repaired, not rebuilt.
    #[serde(default)]
    removed: u64,
    /// Link lists those removals rewrote.
    #[serde(default)]
    repaired: u64,
    /// Neighbor lists are varints of numbers (phase 10), not ids.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    numbered: bool,
    /// The space's epoch (a counter of the file): its numbers' generation.
    #[serde(default, skip_serializing_if = "is_zero")]
    epoch: u64,
    /// The number the next new node gets.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    next_number: u32,
    /// Levels come from a hash of the node id ([`Levels`]); false for a
    /// graph an earlier release built, until it is built again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hashed_levels: bool,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

impl VectorMeta {
    pub(crate) fn new(dimension: usize, params: Params) -> Self {
        Self {
            dimension,
            count: 0,
            entry: None,
            similarity: params.similarity,
            m: params.m,
            ef_construction: params.ef_construction,
            removed: 0,
            repaired: 0,
            numbered: false,
            epoch: 0,
            next_number: 0,
            hashed_levels: true,
        }
    }

    /// The metadata of a space starting over, in the links format `cache`
    /// writes: a numbered space takes a new epoch.
    pub(crate) fn fresh(
        tx: &WriteTransaction,
        dimension: usize,
        params: Params,
        numbered: bool,
    ) -> Result<Self> {
        let mut meta = Self::new(dimension, params);
        if numbered {
            meta.numbered = true;
            meta.epoch = crate::vnumbers::next_epoch(tx)?;
            crate::db::raise_layout(tx, crate::NUMBERS_LAYOUT)?;
            // The tables exist from the first numbered space on.
            tx.open_table(crate::vnumbers::VECTOR_NUMBERS)
                .map_err(storage)?;
            tx.open_table(crate::vnumbers::VECTOR_IDS)
                .map_err(storage)?;
        }
        Ok(meta)
    }

    pub(crate) fn numbered(&self) -> bool {
        self.numbered
    }

    /// How the graph's nodes get their levels.
    fn levels(&self) -> Levels {
        Levels {
            m: self.m,
            hashed: self.hashed_levels,
        }
    }

    pub(crate) fn params(&self) -> Params {
        Params {
            similarity: self.similarity,
            m: self.m,
            ef_construction: self.ef_construction,
        }
    }

    pub(crate) fn removed(&self) -> u64 {
        self.removed
    }

    pub(crate) fn repaired(&self) -> u64 {
        self.repaired
    }

    pub(crate) fn dimension(&self) -> usize {
        self.dimension
    }

    pub(crate) fn count(&self) -> u64 {
        self.count
    }
}

/// How a graph gives its nodes their levels: from `m`, and from a hash of
/// the node id or (graphs an earlier release built) its low bits as they
/// are.
#[derive(Clone, Copy, Debug)]
struct Levels {
    m: usize,
    hashed: bool,
}

impl Default for Levels {
    /// A space with no metadata yet: as a new one will be.
    fn default() -> Self {
        Self {
            m: DEFAULT_M,
            hashed: true,
        }
    }
}

/// The highest layer `node` is on. The id's bits are mixed first: ids
/// whose low bits are not random (sequential ones, `UUID(int=1)`, …)
/// would otherwise all land on the top layer, and every insert would
/// link on every layer. Graphs an earlier release built keep the bits as
/// they are, so that their links stay where their levels say.
fn level_of(node: NodeId, levels: Levels) -> u8 {
    let id = node.as_u128();
    let raw = id as u64;
    let bits = if levels.hashed {
        mix(raw ^ mix((id >> 64) as u64))
    } else {
        raw
    } & ((1 << 52) - 1);
    let uniform = (bits as f64 + 1.0) / (1u64 << 52) as f64;
    let level = (-uniform.ln() / (levels.m.max(2) as f64).ln()).floor();
    (level as u8).min(MAX_LEVEL)
}

/// The splitmix64 finalizer: every input bit moves every output bit.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn max_links(layer: u8, m: usize) -> usize {
    if layer == 0 { 2 * m } else { m }
}

fn normalize(vector: &[f32]) -> Result<Vec<f32>> {
    if vector.iter().any(|value| !value.is_finite()) {
        return Err(Error::Invalid("vector values must be finite".into()));
    }
    let norm = dot(vector, vector).sqrt();
    if norm == 0.0 {
        return Err(Error::Invalid("vector must not be zero".into()));
    }
    // Already normalized (such as an exported vector): keep its exact bits.
    if (norm - 1.0).abs() <= 1e-6 {
        return Ok(vector.to_vec());
    }
    Ok(vector.iter().map(|value| value / norm).collect())
}

/// Distance kernels compiled twice: for any x86-64 processor, and with AVX2
/// (eight floats per instruction instead of four) for those that have it,
/// chosen when the program runs. Both run the same operations in the same
/// order, so their results are identical, bit for bit: the compiler never
/// fuses or reorders float operations on its own.
macro_rules! kernel {
    ($(#[$doc:meta])* $name:ident, $body:ident, $avx2:ident, $a:ident: $ta:ty, $b:ident: $tb:ty) => {
        $(#[$doc])*
        fn $name($a: $ta, $b: $tb) -> f32 {
            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: the processor has AVX2, checked just above.
                return unsafe { $avx2($a, $b) };
            }
            $body($a, $b)
        }

        #[cfg(target_arch = "x86_64")]
        #[target_feature(enable = "avx2")]
        fn $avx2($a: $ta, $b: $tb) -> f32 {
            $body($a, $b)
        }
    };
}

kernel!(
    /// Dot product of two vectors of the same length.
    dot, dot_body, dot_avx2, a: &[f32], b: &[f32]
);
kernel!(
    /// The squared straight-line distance of two vectors.
    squared_l2, squared_l2_body, squared_l2_avx2, a: &[f32], b: &[f32]
);
kernel!(
    /// [`dot`] against a vector stored as little-endian bytes.
    dot_bytes, dot_bytes_body, dot_bytes_avx2, query: &[f32], bytes: &[u8]
);
kernel!(
    /// [`dot`] of a query with a quantized vector, from its bytes.
    dot_q8, dot_q8_body, dot_q8_avx2, query: &[f32], bytes: &[u8]
);

/// Dot product with eight independent sums, so that the compiler can use
/// SIMD instructions. Both slices have the same length.
#[inline(always)]
fn dot_body(a: &[f32], b: &[f32]) -> f32 {
    let (a_chunks, a_rest) = a.as_chunks::<8>();
    let (b_chunks, b_rest) = b.as_chunks::<8>();
    let mut sums = [0.0f32; 8];
    for (x, y) in a_chunks.iter().zip(b_chunks) {
        for lane in 0..8 {
            sums[lane] += x[lane] * y[lane];
        }
    }
    let rest: f32 = a_rest.iter().zip(b_rest).map(|(x, y)| x * y).sum();
    sums.iter().sum::<f32>() + rest
}

/// The squared straight-line distance, with eight independent sums.
#[inline(always)]
fn squared_l2_body(a: &[f32], b: &[f32]) -> f32 {
    let (a_chunks, a_rest) = a.as_chunks::<8>();
    let (b_chunks, b_rest) = b.as_chunks::<8>();
    let mut sums = [0.0f32; 8];
    for (x, y) in a_chunks.iter().zip(b_chunks) {
        for lane in 0..8 {
            let d = x[lane] - y[lane];
            sums[lane] += d * d;
        }
    }
    let rest: f32 = a_rest
        .iter()
        .zip(b_rest)
        .map(|(x, y)| (x - y) * (x - y))
        .sum();
    sums.iter().sum::<f32>() + rest
}

/// [`squared_l2`] against a vector stored as little-endian bytes.
fn squared_l2_bytes(query: &[f32], bytes: &[u8]) -> f32 {
    let (values, _) = bytes.as_chunks::<4>();
    query
        .iter()
        .zip(values)
        .map(|(x, value)| {
            let d = x - f32::from_le_bytes(*value);
            d * d
        })
        .sum()
}

/// [`squared_l2`] against a quantized vector.
fn squared_l2_q8(query: &[f32], bytes: &[u8]) -> f32 {
    let Some((scale, values)) = bytes.split_first_chunk::<4>() else {
        return f32::INFINITY;
    };
    let scale = f32::from_le_bytes(*scale) / 127.0;
    query
        .iter()
        .zip(values)
        .map(|(x, q)| {
            let d = x - f32::from(*q as i8) * scale;
            d * d
        })
        .sum()
}

/// The distance from `query` to a stored vector, from its bytes.
fn distance_bytes(similarity: Similarity, query: &[f32], bytes: &[u8], quantized: bool) -> f32 {
    match (similarity, quantized) {
        (Similarity::Cosine, false) => 1.0 - dot_bytes(query, bytes),
        (Similarity::Cosine, true) => 1.0 - dot_q8(query, bytes),
        (Similarity::Dot, false) => -dot_bytes(query, bytes),
        (Similarity::Dot, true) => -dot_q8(query, bytes),
        (Similarity::Euclidean, false) => squared_l2_bytes(query, bytes),
        (Similarity::Euclidean, true) => squared_l2_q8(query, bytes),
    }
}

/// [`dot`] against a vector stored as little-endian bytes, without decoding
/// it first. The sums run in the same order, so the result is identical.
#[inline(always)]
fn dot_bytes_body(query: &[f32], bytes: &[u8]) -> f32 {
    let (query_chunks, query_rest) = query.as_chunks::<8>();
    let (byte_chunks, _) = bytes.as_chunks::<32>();
    let mut sums = [0.0f32; 8];
    for (x, chunk) in query_chunks.iter().zip(byte_chunks) {
        let (values, _) = chunk.as_chunks::<4>();
        for lane in 0..8 {
            sums[lane] += x[lane] * f32::from_le_bytes(values[lane]);
        }
    }
    let (rest_bytes, _) = bytes[query_chunks.len() * 32..].as_chunks::<4>();
    let rest: f32 = query_rest
        .iter()
        .zip(rest_bytes)
        .map(|(x, value)| x * f32::from_le_bytes(*value))
        .sum();
    sums.iter().sum::<f32>() + rest
}

/// A vector quantized: its largest absolute value, then each
/// value scaled so that one becomes 127, rounded to a signed byte.
pub(crate) fn quantize(vector: &[f32]) -> Vec<u8> {
    let scale = vector
        .iter()
        .fold(0.0f32, |most, value| most.max(value.abs()));
    let mut out = Vec::with_capacity(4 + vector.len());
    out.extend_from_slice(&scale.to_le_bytes());
    let factor = if scale > 0.0 { 127.0 / scale } else { 0.0 };
    out.extend(
        vector
            .iter()
            .map(|value| (value * factor).round().clamp(-127.0, 127.0) as i8 as u8),
    );
    out
}

/// [`dot`] of `query` with a quantized vector, from its bytes.
#[inline(always)]
fn dot_q8_body(query: &[f32], bytes: &[u8]) -> f32 {
    let Some((scale, values)) = bytes.split_first_chunk::<4>() else {
        return 0.0;
    };
    let scale = f32::from_le_bytes(*scale) / 127.0;
    let (query_chunks, query_rest) = query.as_chunks::<8>();
    let (value_chunks, value_rest) = values.as_chunks::<8>();
    let mut sums = [0.0f32; 8];
    for (x, q) in query_chunks.iter().zip(value_chunks) {
        for lane in 0..8 {
            sums[lane] += x[lane] * f32::from(q[lane] as i8);
        }
    }
    let rest: f32 = query_rest
        .iter()
        .zip(value_rest)
        .map(|(x, q)| x * f32::from(*q as i8))
        .sum();
    (sums.iter().sum::<f32>() + rest) * scale
}

fn vector_bytes(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn bytes_vector(bytes: &[u8]) -> Vec<f32> {
    let (chunks, _) = bytes.as_chunks::<4>();
    chunks
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}

fn links_bytes(links: &[u128]) -> Vec<u8> {
    links.iter().flat_map(|id| id.to_le_bytes()).collect()
}

fn bytes_links(bytes: &[u8]) -> Vec<u128> {
    let (chunks, _) = bytes.as_chunks::<16>();
    chunks
        .iter()
        .map(|chunk| u128::from_le_bytes(*chunk))
        .collect()
}

pub(crate) fn read_meta(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    ns: &str,
) -> Result<Option<VectorMeta>> {
    match table.get(ns).map_err(storage)? {
        Some(guard) => decode(guard.value()).map(Some),
        None => Ok(None),
    }
}

pub(crate) fn embedding(
    vectors: &impl ReadableTable<RecordKey, &'static [u8]>,
    ns: &str,
    node: NodeId,
) -> Result<Option<Vec<f32>>> {
    Ok(vectors
        .get((ns, node.as_u128()))
        .map_err(storage)?
        .map(|guard| bytes_vector(guard.value())))
}

/// Decoded vectors (`None`: the node has none) and link lists of one
/// namespace's graph.
struct NamespaceCache {
    vectors: IdMap<u128, Option<Arc<[f32]>>>,
    /// Quantized vectors, as stored: what planning walks the graph with.
    quantized: IdMap<u128, Option<Arc<[u8]>>>,
    links: IdMap<(u128, u8), Arc<[u128]>>,
    /// Numbers of nodes in a numbered space, as this transaction knows
    /// them, both ways.
    numbers: IdMap<u128, u32>,
    ids: IdMap<u32, u128>,
    /// The bytes it may take, roughly.
    budget: usize,
    /// The bytes of one cached vector, entry included (from the dimension).
    vector_bytes: usize,
}

impl NamespaceCache {
    fn new(budget: usize) -> Self {
        Self {
            vectors: IdMap::default(),
            quantized: IdMap::default(),
            links: IdMap::default(),
            numbers: IdMap::default(),
            ids: IdMap::default(),
            budget,
            vector_bytes: 0,
        }
    }

    /// The bytes it takes, estimated: a map entry, a vector of the
    /// namespace's dimension, and link lists of up to `M0` neighbors.
    fn bytes(&self) -> usize {
        const ENTRY: usize = 64;
        self.vectors.len() * (ENTRY + self.vector_bytes)
            + self.quantized.len() * (ENTRY + self.vector_bytes / 4 + 4)
            + self.links.len() * (ENTRY + 2 * DEFAULT_M * 16)
    }

    /// Over its budget, it drops the vectors and the lists of layer 0 and
    /// keeps the lists of the upper layers: every insert walks down
    /// through them, and they are a small part of the graph (one node in
    /// `m` reaches layer 1). If those alone take half the budget, it
    /// drops everything.
    fn trim(&mut self, dimension: usize) {
        self.vector_bytes = dimension * 4;
        if self.bytes() > self.budget {
            self.vectors.clear();
            self.quantized.clear();
            self.links.retain(|(_, layer), _| *layer > 0);
            if self.bytes() > self.budget / 2 {
                self.links.clear();
            }
        }
    }
}

/// The vector-graph cache of a write transaction, per namespace. It lives
/// as long as the transaction, so it never outlives the data it copies.
pub(crate) struct Cache {
    namespaces: HashMap<String, NamespaceCache>,
    /// The bytes each namespace's cache may take.
    budget: usize,
    /// Vectors stored in this transaction and not yet in their graph, in
    /// the order they were written: `(space, id, vector as stored)`.
    pending: Vec<(String, u128, Arc<[f32]>)>,
    /// Per space, ids whose vector this transaction removed or replaced: a
    /// snapshot still has the old one.
    removed: HashMap<String, IdSet<u128>>,
    /// Spaces whose tables this transaction changed directly (cleared,
    /// rebuilt): a snapshot's graph says nothing about them.
    stale: HashSet<String>,
    /// Spaces already flushed once in this transaction: a snapshot lacks
    /// what that flush linked.
    flushed: HashSet<String>,
    /// New spaces store their links by number (phase 10).
    pub(crate) numbered: bool,
    /// Numbers back to nodes, shared by readers.
    pub(crate) numbers: Arc<crate::vnumbers::Cache>,
    /// Quantized vectors, shared by readers.
    pub(crate) quantized: Arc<QuantizedCache>,
}

impl Default for Cache {
    fn default() -> Self {
        Self::new(DEFAULT_VECTOR_CACHE)
    }
}

impl Cache {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            namespaces: HashMap::new(),
            budget,
            pending: Vec::new(),
            removed: HashMap::new(),
            stale: HashSet::new(),
            flushed: HashSet::new(),
            numbered: true,
            numbers: Arc::default(),
            quantized: Arc::default(),
        }
    }

    fn namespace(&mut self, ns: &str) -> &mut NamespaceCache {
        if !self.namespaces.contains_key(ns) {
            self.namespaces
                .insert(ns.to_owned(), NamespaceCache::new(self.budget));
        }
        self.namespaces.get_mut(ns).expect("inserted above")
    }

    /// Drops what is cached for `ns`, after its tables were changed
    /// directly: the vectors waiting to join its graph went with them.
    pub(crate) fn forget(&mut self, ns: &str) {
        self.namespaces.remove(ns);
        // (Numbers of `ns` it knew go with its cache.)
        self.pending.retain(|(space, _, _)| space != ns);
        self.stale.insert(ns.to_owned());
    }
}

/// The memory, by default, of the quantized vectors kept for every reader
/// ([`QuantizedCache`]).
pub const DEFAULT_QUANTIZED_CACHE: usize = 256 * 1024 * 1024;

/// Slots in one segment of a space's quantized vectors (by vector number).
const SLOTS: usize = 1 << 14;

/// One segment of a space's kept quantized vectors: the slot of number `n`
/// holds the node's id (16 little-endian bytes) and then its quantized
/// vector as stored, in one allocation.
type Segment = Arc<[std::sync::OnceLock<Box<[u8]>>]>;

/// Quantized vectors of numbered spaces, kept in memory for every reader:
/// searches and the planning of inserts walk the graph with them instead of
/// reading each one from redb, for as long as they hold.
///
/// Within a space's epoch a node's vector changes only when it is removed
/// or replaced, and each removal counts in the space's `removed`; inserts
/// add vectors and change none. So what a space keeps holds while its epoch
/// and `removed` stay the same, across any number of commits that insert.
/// A reader whose committed snapshot shows newer values starts the space
/// over; one with older values reads redb. Entries come from committed
/// snapshots only, and past the budget no more are kept.
pub(crate) struct QuantizedCache {
    budget: std::sync::atomic::AtomicUsize,
    /// Bytes kept, every space together.
    used: Arc<std::sync::atomic::AtomicUsize>,
    spaces: std::sync::Mutex<HashMap<String, Arc<SpaceQuantized>>>,
}

impl Default for QuantizedCache {
    fn default() -> Self {
        Self::new(DEFAULT_QUANTIZED_CACHE)
    }
}

impl QuantizedCache {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            budget: std::sync::atomic::AtomicUsize::new(budget),
            used: Arc::default(),
            spaces: std::sync::Mutex::default(),
        }
    }

    pub(crate) fn set_budget(&self, budget: usize) {
        self.budget
            .store(budget, std::sync::atomic::Ordering::Relaxed);
        if budget == 0 {
            self.clear();
        }
    }

    /// Forgets every space (the data changed under it: a restore).
    pub(crate) fn clear(&self) {
        self.spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// What `space` keeps for a committed snapshot whose metadata is
    /// `meta`; `None` when nothing may be kept for it.
    fn space(&self, space: &str, meta: &VectorMeta) -> Option<Arc<SpaceQuantized>> {
        let budget = self.budget.load(std::sync::atomic::Ordering::Relaxed);
        if budget == 0 || !meta.numbered || meta.epoch == 0 {
            return None;
        }
        let key = (meta.epoch, meta.removed);
        let mut spaces = self.spaces.lock().unwrap_or_else(|e| e.into_inner());
        match spaces.get(space) {
            Some(kept) if (kept.epoch, kept.removed) == key => return Some(kept.clone()),
            // An older snapshot: what is kept may not hold for it.
            Some(kept) if (kept.epoch, kept.removed) > key => return None,
            _ => {}
        }
        let fresh = Arc::new(SpaceQuantized {
            epoch: meta.epoch,
            removed: meta.removed,
            segments: std::sync::RwLock::default(),
            bytes: std::sync::atomic::AtomicUsize::new(0),
            used: self.used.clone(),
            budget,
        });
        spaces.insert(space.to_owned(), fresh.clone());
        Some(fresh)
    }
}

/// One space's quantized vectors in a [`QuantizedCache`], at one epoch and
/// count of removals, by vector number: within an epoch each node keeps its
/// number, so a slot, once filled, holds for as long as the space does.
/// Walks read the slots of the numbers a list stores directly, without
/// turning them into ids or taking a lock.
pub(crate) struct SpaceQuantized {
    epoch: u64,
    removed: u64,
    /// Segments of [`SLOTS`] slots; the list is replaced, never changed,
    /// so a walk takes it once.
    segments: std::sync::RwLock<Arc<Vec<Segment>>>,
    /// Bytes this space keeps, and every space together.
    bytes: std::sync::atomic::AtomicUsize,
    used: Arc<std::sync::atomic::AtomicUsize>,
    budget: usize,
}

impl SpaceQuantized {
    /// The segments as they are now.
    fn segments(&self) -> Arc<Vec<Segment>> {
        self.segments
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Keeps `bytes`, the quantized vector of node `id`, numbered `number`,
    /// while the budget allows.
    fn put(&self, number: u32, id: u128, bytes: &[u8]) {
        use std::sync::atomic::Ordering::Relaxed;
        let (segment, slot) = (number as usize / SLOTS, number as usize % SLOTS);
        // The allocation, its id and its overhead, roughly.
        let cost = bytes.len() + 48;
        if self.used.load(Relaxed) + cost > self.budget {
            return;
        }
        let mut segments = self.segments();
        if segments.len() <= segment {
            let mut list = self.segments.write().unwrap_or_else(|e| e.into_inner());
            if list.len() <= segment {
                // Each slot is a pointer and its state.
                let grown = (segment + 1 - list.len()) * SLOTS * 16;
                if self.used.load(Relaxed) + grown + cost > self.budget {
                    return;
                }
                let mut longer = Vec::with_capacity(segment + 1);
                longer.extend(list.iter().cloned());
                while longer.len() <= segment {
                    longer.push((0..SLOTS).map(|_| std::sync::OnceLock::new()).collect());
                }
                *list = Arc::new(longer);
                self.bytes.fetch_add(grown, Relaxed);
                self.used.fetch_add(grown, Relaxed);
            }
            segments = list.clone();
        }
        let mut kept = Vec::with_capacity(16 + bytes.len());
        kept.extend_from_slice(&id.to_le_bytes());
        kept.extend_from_slice(bytes);
        if segments[segment][slot].set(kept.into()).is_ok() {
            self.bytes.fetch_add(cost, Relaxed);
            self.used.fetch_add(cost, Relaxed);
        }
    }
}

/// The kept slot of `number` in `segments`: the node's id and its quantized
/// vector.
#[inline]
fn kept_slot(segments: &[Segment], number: u32) -> Option<(u128, &[u8])> {
    let bytes = segments
        .get(number as usize / SLOTS)?
        .get(number as usize % SLOTS)?
        .get()?;
    let (id, vector) = bytes.split_at(16);
    Some((u128::from_le_bytes(id.try_into().ok()?), vector))
}

impl Drop for SpaceQuantized {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.used.fetch_sub(self.bytes.load(Relaxed), Relaxed);
    }
}

/// Asks the processor to load `bytes` into its cache, without waiting.
#[inline]
fn prefetch_bytes(bytes: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    for line in bytes.chunks(64) {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        // SAFETY: a prefetch only hints the processor; it reads nothing and
        // never faults, and the pointer is into a live slice anyway.
        unsafe { _mm_prefetch::<_MM_HINT_T0>(line.as_ptr().cast()) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = bytes;
}

/// A candidate ordered by distance (smaller is closer).
#[derive(Clone, Copy, Debug)]
struct Scored(f32, u128);

impl PartialEq for Scored {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Scored {}

impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0).then(self.1.cmp(&other.1))
    }
}

/// Read access to one space's HNSW graph.
struct Space<'a, V, L> {
    ns: &'a str,
    similarity: Similarity,
    vectors: &'a V,
    links: &'a L,
    /// `None` for searches: they visit each vector once, so decoding and
    /// keeping vectors would only cost.
    cache: Option<&'a mut NamespaceCache>,
    /// `vectors` holds quantized vectors (searches).
    quantized: bool,
    /// The space's quantized vectors kept for every reader, when the
    /// snapshot is committed and the space numbered ([`QuantizedCache`]):
    /// with `quantized` and `resolve`, layers are walked by number.
    shared: Option<&'a SpaceQuantized>,
    /// Lists by number: how numbers map back to nodes.
    resolve: Option<&'a dyn crate::vnumbers::Resolve>,
    /// The numbers of the nodes walks by number found, so that a walk on
    /// the next layer starts from them.
    found: IdMap<u128, u32>,
}

impl<V, L> Space<'_, V, L>
where
    V: ReadableTable<RecordKey, &'static [u8]>,
    L: ReadableTable<LinkKey, &'static [u8]>,
{
    fn vector(&mut self, id: u128) -> Result<Option<Arc<[f32]>>> {
        if let Some(cached) = self.cache.as_ref().and_then(|cache| cache.vectors.get(&id)) {
            return Ok(cached.clone());
        }
        let vector: Option<Arc<[f32]>> = self
            .vectors
            .get((self.ns, id))
            .map_err(storage)?
            .map(|guard| bytes_vector(guard.value()).into());
        if let Some(cache) = self.cache.as_mut() {
            cache.vectors.insert(id, vector.clone());
        }
        Ok(vector)
    }

    /// `None` when the node has no vector: links may point to removed nodes.
    fn distance(&mut self, query: &[f32], id: u128) -> Result<Option<f32>> {
        let similarity = self.similarity;
        if self.quantized {
            return self.distance_quantized(query, id);
        }
        if let Some(cached) = self.cache.as_ref().and_then(|cache| cache.vectors.get(&id)) {
            return Ok(cached
                .as_ref()
                .map(|vector| similarity.distance(query, vector)));
        }
        Ok(self
            .vectors
            .get((self.ns, id))
            .map_err(storage)?
            .map(|guard| distance_bytes(similarity, query, guard.value(), self.quantized)))
    }

    /// [`Space::distance`] on a space of quantized vectors: a cache keeps
    /// their bytes (a quarter of the exact vector's).
    fn distance_quantized(&mut self, query: &[f32], id: u128) -> Result<Option<f32>> {
        let similarity = self.similarity;
        if let Some(cache) = self.cache.as_mut() {
            let bytes = match cache.quantized.get(&id) {
                Some(cached) => cached.clone(),
                None => {
                    let bytes: Option<Arc<[u8]>> = self
                        .vectors
                        .get((self.ns, id))
                        .map_err(storage)?
                        .map(|guard| guard.value().into());
                    cache.quantized.insert(id, bytes.clone());
                    bytes
                }
            };
            return Ok(bytes.map(|bytes| distance_bytes(similarity, query, &bytes, true)));
        }
        Ok(self
            .vectors
            .get((self.ns, id))
            .map_err(storage)?
            .map(|guard| distance_bytes(similarity, query, guard.value(), true)))
    }

    fn links(&mut self, id: u128, layer: u8) -> Result<Arc<[u128]>> {
        if let Some(cached) = self
            .cache
            .as_ref()
            .and_then(|cache| cache.links.get(&(id, layer)))
        {
            return Ok(cached.clone());
        }
        let links: Arc<[u128]> = match self.links.get((self.ns, id, layer)).map_err(storage)? {
            Some(guard) => match self.resolve {
                Some(resolve) => {
                    let numbers = crate::vnumbers::numbers_of(guard.value());
                    let mut ids = Vec::with_capacity(numbers.len());
                    match self.cache.as_mut() {
                        // A write: what it knows first, and it learns the
                        // numbers it will store again.
                        Some(cache) => {
                            for number in numbers {
                                if let Some(id) = cache.ids.get(&number) {
                                    ids.push(*id);
                                } else if let Some(id) = resolve.id(number)? {
                                    cache.numbers.insert(id, number);
                                    cache.ids.insert(number, id);
                                    ids.push(id);
                                }
                            }
                        }
                        None => {
                            resolve.ids(&numbers, &mut ids)?;
                            ids.retain(|id| *id != 0);
                        }
                    }
                    ids.into()
                }
                None => bytes_links(guard.value()).into(),
            },
            None => Arc::from([]),
        };
        if let Some(cache) = self.cache.as_mut() {
            cache.links.insert((id, layer), links.clone());
        }
        Ok(links)
    }

    /// The `ef` nodes closest to `query` on `layer`, closest first.
    fn search_layer(
        &mut self,
        query: &[f32],
        entries: &[Scored],
        ef: usize,
        layer: u8,
    ) -> Result<Vec<Scored>> {
        self.search_layer_with(query, entries, ef, layer, &mut |_| Ok(true))
    }

    /// [`Space::search_layer`] keeping only the nodes `keep` accepts. The
    /// others are still walked through, so the walk reaches past them: it
    /// goes on while fewer than `ef` are kept or a candidate is closer than
    /// the farthest kept one.
    fn search_layer_with(
        &mut self,
        query: &[f32],
        entries: &[Scored],
        ef: usize,
        layer: u8,
        keep: &mut dyn FnMut(u128) -> Result<bool>,
    ) -> Result<Vec<Scored>> {
        if self.quantized
            && let (Some(shared), Some(resolve)) = (self.shared, self.resolve)
        {
            return self.search_layer_numbers(shared, resolve, query, entries, ef, layer, keep);
        }
        let mut visited: IdSet<u128> = entries.iter().map(|entry| entry.1).collect();
        let mut candidates: BinaryHeap<Reverse<Scored>> =
            entries.iter().copied().map(Reverse).collect();
        let mut results: BinaryHeap<Scored> = BinaryHeap::new();
        for entry in entries {
            if keep(entry.1)? {
                results.push(*entry);
            }
        }
        let mut fresh: Vec<u128> = Vec::new();
        while let Some(Reverse(candidate)) = candidates.pop() {
            if results.len() >= ef && results.peek().is_some_and(|worst| candidate.0 > worst.0) {
                break;
            }
            fresh.clear();
            fresh.extend(
                self.links(candidate.1, layer)?
                    .iter()
                    .copied()
                    .filter(|neighbor| visited.insert(*neighbor)),
            );
            for &neighbor in &fresh {
                let Some(distance) = self.distance(query, neighbor)? else {
                    continue;
                };
                if results.len() < ef || results.peek().is_some_and(|worst| distance < worst.0) {
                    candidates.push(Reverse(Scored(distance, neighbor)));
                    if keep(neighbor)? {
                        results.push(Scored(distance, neighbor));
                        if results.len() > ef {
                            results.pop();
                        }
                    }
                }
            }
        }
        Ok(results.into_sorted_vec())
    }

    /// [`Space::search_layer_with`] on a numbered space whose quantized
    /// vectors are kept for every reader: lists are read as numbers, and a
    /// number's slot gives its node and vector at once, without turning the
    /// list into ids, hashing them or taking a lock. Each node has one
    /// number, so the same nodes are visited in the same order, with the
    /// same distances: the result is the same.
    #[allow(clippy::too_many_arguments)]
    fn search_layer_numbers(
        &mut self,
        shared: &SpaceQuantized,
        resolve: &dyn crate::vnumbers::Resolve,
        query: &[f32],
        entries: &[Scored],
        ef: usize,
        layer: u8,
        keep: &mut dyn FnMut(u128) -> Result<bool>,
    ) -> Result<Vec<Scored>> {
        let similarity = self.similarity;
        let segments = shared.segments();
        let mut visited: IdSet<u32> = IdSet::default();
        // Entries whose number is not known (the entry point): they are
        // told apart by id.
        let mut unknown: Vec<u128> = Vec::new();
        let mut results: BinaryHeap<(Scored, u32)> = BinaryHeap::new();
        for entry in entries {
            let number = match self.found.get(&entry.1) {
                Some(&number) => {
                    visited.insert(number);
                    number
                }
                None => {
                    unknown.push(entry.1);
                    u32::MAX
                }
            };
            if keep(entry.1)? {
                results.push((*entry, number));
            }
        }
        let mut candidates: BinaryHeap<Reverse<Scored>> =
            entries.iter().copied().map(Reverse).collect();
        // A candidate's neighbors not seen yet, and their kept slots, asked
        // of the processor's cache all together: one by one, each distance
        // waited for its vector to come from memory.
        let mut fresh: Vec<u32> = Vec::new();
        let mut slots: Vec<Option<(u128, &[u8])>> = Vec::new();
        while let Some(Reverse(candidate)) = candidates.pop() {
            if results.len() >= ef && results.peek().is_some_and(|worst| candidate.0 > worst.0.0) {
                break;
            }
            fresh.clear();
            if let Some(guard) = self
                .links
                .get((self.ns, candidate.1, layer))
                .map_err(storage)?
            {
                crate::vnumbers::numbers_into(guard.value(), &mut fresh);
            }
            fresh.retain(|number| visited.insert(*number));
            slots.clear();
            for &number in &fresh {
                let slot = kept_slot(&segments, number);
                if let Some((_, bytes)) = slot {
                    prefetch_bytes(bytes);
                }
                slots.push(slot);
            }
            for (at, &number) in fresh.iter().enumerate() {
                let (neighbor, distance) = match slots[at] {
                    Some((id, bytes)) => (id, distance_bytes(similarity, query, bytes, true)),
                    None => {
                        let Some(id) = resolve.id(number)? else {
                            continue;
                        };
                        let Some(guard) = self.vectors.get((self.ns, id)).map_err(storage)? else {
                            continue;
                        };
                        let bytes = guard.value();
                        shared.put(number, id, bytes);
                        (id, distance_bytes(similarity, query, bytes, true))
                    }
                };
                if !unknown.is_empty() && unknown.contains(&neighbor) {
                    continue;
                }
                if results.len() < ef || results.peek().is_some_and(|worst| distance < worst.0.0) {
                    candidates.push(Reverse(Scored(distance, neighbor)));
                    if keep(neighbor)? {
                        results.push((Scored(distance, neighbor), number));
                        if results.len() > ef {
                            results.pop();
                        }
                    }
                }
            }
        }
        let sorted = results.into_sorted_vec();
        let mut out = Vec::with_capacity(sorted.len());
        for (scored, number) in sorted {
            if number != u32::MAX {
                self.found.insert(scored.1, number);
            }
            out.push(scored);
        }
        Ok(out)
    }

    /// Chooses up to `m` neighbors from `candidates` (closest first) with the
    /// paper's heuristic: skip a candidate that is closer to an already chosen
    /// neighbor than to the base, so links spread in different directions.
    /// Skipped candidates fill the remaining slots.
    fn select(&mut self, candidates: &[Scored], m: usize) -> Result<Vec<u128>> {
        let mut chosen: Vec<(u128, Arc<[f32]>)> = Vec::new();
        let mut skipped = Vec::new();
        for &Scored(distance, id) in candidates {
            if chosen.len() >= m {
                break;
            }
            let Some(vector) = self.vector(id)? else {
                continue;
            };
            let similarity = self.similarity;
            if chosen
                .iter()
                .all(|(_, other)| similarity.distance(&vector, other) > distance)
            {
                chosen.push((id, vector));
            } else {
                skipped.push(id);
            }
        }
        let mut out: Vec<u128> = chosen.into_iter().map(|(id, _)| id).collect();
        out.extend(skipped.into_iter().take(m.saturating_sub(out.len())));
        Ok(out)
    }

    /// Reduces `links` of `base` to `m`, keeping the best by the heuristic.
    fn prune(&mut self, base: u128, links: &[u128], m: usize) -> Result<Vec<u128>> {
        let Some(base_vector) = self.vector(base)? else {
            return Ok(Vec::new());
        };
        let mut scored = Vec::new();
        for &id in links {
            if id == base {
                continue;
            }
            if let Some(distance) = self.distance(&base_vector, id)? {
                scored.push(Scored(distance, id));
            }
        }
        scored.sort();
        scored.dedup_by_key(|item| item.1);
        self.select(&scored, m)
    }

    /// Greedy descent from the entry point (on layers up to `top`, its
    /// level) down to `layer + 1`.
    fn descend(&mut self, query: &[f32], entry: NodeId, top: u8, layer: u8) -> Result<Vec<Scored>> {
        let entry = entry.as_u128();
        let Some(distance) = self.distance(query, entry)? else {
            return Ok(Vec::new());
        };
        let mut entries = vec![Scored(distance, entry)];
        for current in (layer + 1..=top).rev() {
            entries = self.search_layer(query, &entries, 1, current)?;
        }
        Ok(entries)
    }
}

/// Stores `vector` for `node`, replacing any previous vector; it joins the
/// graph when the transaction commits ([`flush`]).
pub(crate) fn insert(
    tx: &WriteTransaction,
    cache: &mut Cache,
    ns: &str,
    node: NodeId,
    vector: &[f32],
) -> Result<()> {
    let params = {
        let table = tx.open_table(VECTOR_META).map_err(storage)?;
        read_meta(&table, ns)?.map_or(Params::default(), |meta| Params {
            similarity: meta.similarity,
            m: meta.m,
            ef_construction: meta.ef_construction,
        })
    };
    let query = params.similarity.prepare(vector)?;
    remove(tx, cache, ns, node)?;

    let existing = {
        let table = tx.open_table(VECTOR_META).map_err(storage)?;
        read_meta(&table, ns)?
    };
    let mut meta = match existing {
        Some(meta) => meta,
        None => VectorMeta::fresh(tx, query.len(), params, cache.numbered)?,
    };
    let id = node.as_u128();
    if meta.numbered {
        let mut next = meta.next_number;
        let space_cache = cache.namespace(ns);
        crate::vnumbers::number_of(
            tx,
            ns,
            id,
            &mut next,
            &mut space_cache.numbers,
            &mut space_cache.ids,
        )?;
        meta.next_number = next;
    }
    let mut meta_table = tx.open_table(VECTOR_META).map_err(storage)?;
    if meta.count > 0 && meta.dimension != query.len() {
        return Err(Error::Invalid(format!(
            "{} stores vectors of dimension {}, got {}",
            describe_space(ns),
            meta.dimension,
            query.len()
        )));
    }
    meta.dimension = query.len();
    meta.count += 1;
    meta_table
        .insert(ns, encode(&meta)?.as_slice())
        .map_err(storage)?;

    tx.open_table(VECTORS)
        .map_err(storage)?
        .insert((ns, id), vector_bytes(&query).as_slice())
        .map_err(storage)?;
    tx.open_table(VECTORS_Q8)
        .map_err(storage)?
        .insert((ns, id), quantize(&query).as_slice())
        .map_err(storage)?;
    let stored: Arc<[f32]> = Arc::from(query.as_slice());
    let space = cache.namespace(ns);
    space.trim(query.len());
    space.vectors.insert(id, Some(stored.clone()));
    cache.pending.push((ns.to_owned(), id, stored));
    Ok(())
}

/// Links a stored vector into its graph, the way one insert does: searches
/// the graph as it is in `tx` and writes the lists.
fn link(tx: &WriteTransaction, cache: &mut Cache, ns: &str, id: u128, query: &[f32]) -> Result<()> {
    let mut meta_table = tx.open_table(VECTOR_META).map_err(storage)?;
    let mut meta = read_meta(&meta_table, ns)?
        .ok_or_else(|| Error::Storage(format!("vector metadata missing for {ns:?}")))?;
    let (similarity, m) = (meta.similarity, meta.m);
    let node = NodeId::from_u128(id);
    let writing = writing_resolver(tx, cache, ns, &meta)?;
    let resolve = writing.as_ref().map(|w| w as &dyn crate::vnumbers::Resolve);
    let numbered = meta.numbered;
    let vectors = tx.open_table(VECTORS).map_err(storage)?;
    let mut links = tx.open_table(HNSW_LINKS).map_err(storage)?;
    let cache = cache.namespace(ns);
    let levels = meta.levels();
    let level = level_of(node, levels);

    if let Some(entry) = meta.entry {
        let entry_level = level_of(entry, levels);
        let mut entries = Space {
            ns,
            similarity,
            vectors: &vectors,
            links: &links,
            cache: Some(&mut *cache),
            quantized: false,
            shared: None,
            resolve,
            found: IdMap::default(),
        }
        .descend(query, entry, entry_level, level.min(entry_level))?;

        for layer in (0..=level.min(entry_level)).rev() {
            // Read phase: compute every link list of this layer…
            let mut space = Space {
                ns,
                similarity,
                vectors: &vectors,
                links: &links,
                cache: Some(&mut *cache),
                quantized: false,
                shared: None,
                resolve,
                found: IdMap::default(),
            };
            let mut found = space.search_layer(query, &entries, meta.ef_construction, layer)?;
            // Links left pointing at this id (from before it lost its vector)
            // lead the search back to the node itself: never its own neighbor.
            found.retain(|Scored(_, other)| *other != id);
            let own = space.select(&found, m)?;
            let mut updates = vec![(id, own.clone())];
            for &neighbor in &own {
                let mut list = space.links(neighbor, layer)?.to_vec();
                list.push(id);
                if list.len() > max_links(layer, m) {
                    list = space.prune(neighbor, &list, max_links(layer, m))?;
                }
                updates.push((neighbor, list));
            }
            entries = found;
            // …then write them, to the table and the cache.
            for (node, list) in updates {
                let bytes = stored_list(tx, ns, numbered, &list, &mut cache.numbers)?;
                links
                    .insert((ns, node, layer), bytes.as_slice())
                    .map_err(storage)?;
                cache.links.insert((node, layer), list.into());
            }
        }
        if level > entry_level {
            meta.entry = Some(node);
        }
    } else {
        meta.entry = Some(node);
    }
    meta_table
        .insert(ns, encode(&meta)?.as_slice())
        .map_err(storage)?;
    Ok(())
}

/// Below this many new vectors in a space, a flush links them one by one:
/// planning would not pay for its threads.
const PLAN_MIN: usize = 2;
/// Above this many, too: the other new vectors are candidate neighbors of
/// each, compared one by one.
const PLAN_MAX: usize = 4_096;

/// Links the vectors written in this transaction into their graphs. Each
/// space's new vectors are planned on a read snapshot of `database` (what
/// this transaction started from) when there are several, else linked one
/// by one.
pub(crate) fn flush(
    tx: &WriteTransaction,
    cache: &mut Cache,
    database: &crate::db::Gate,
) -> Result<()> {
    if cache.pending.is_empty() {
        return Ok(());
    }
    let pending = std::mem::take(&mut cache.pending);
    let mut spaces: Vec<(String, Vec<NewVector>)> = Vec::new();
    for (space, id, vector) in pending {
        match spaces.iter_mut().find(|(name, _)| *name == space) {
            Some((_, items)) => items.push((id, vector)),
            None => spaces.push((space, vec![(id, vector)])),
        }
    }
    for (space, items) in spaces {
        // Only vectors still stored: a later write may have removed them.
        let items: Vec<(u128, Arc<[f32]>)> = {
            let vectors = tx.open_table(VECTORS).map_err(storage)?;
            let mut kept = Vec::with_capacity(items.len());
            for (id, vector) in items {
                if vectors
                    .get((space.as_str(), id))
                    .map_err(storage)?
                    .is_some()
                {
                    kept.push((id, vector));
                }
            }
            kept
        };
        let planned = (PLAN_MIN..=PLAN_MAX).contains(&items.len())
            && !cache.stale.contains(&space)
            && !cache.flushed.contains(&space);
        if planned {
            plan_and_apply(tx, cache, database, &space, &items)?;
        } else {
            for (id, vector) in &items {
                link(tx, cache, &space, *id, vector)?;
            }
        }
        cache.flushed.insert(space);
    }
    Ok(())
}

/// A vector waiting to join its graph: its node, and the vector as stored.
type NewVector = (u128, Arc<[f32]>);

/// What one new vector's insert will write, worked out on a snapshot.
struct Plan {
    id: u128,
    level: u8,
    /// Per layer, its own neighbors.
    own: Vec<Vec<u128>>,
    /// Per layer, each neighbor that gains it: the neighbor's list in the
    /// snapshot (`None` for another new vector), its list with this one,
    /// and that list as stored when planning knew every number in it.
    gains: Vec<Vec<Gain>>,
}

type Gain = (u128, Option<Arc<[u128]>>, Vec<u128>, Option<Vec<u8>>);

/// The heuristic of [`Space::select`], over vectors from `vector`.
fn select_from(
    candidates: &[Scored],
    m: usize,
    similarity: Similarity,
    vector: &mut dyn FnMut(u128) -> Result<Option<Arc<[f32]>>>,
) -> Result<Vec<u128>> {
    let mut chosen: Vec<(u128, Arc<[f32]>)> = Vec::new();
    let mut skipped = Vec::new();
    for &Scored(distance, id) in candidates {
        if chosen.len() >= m {
            break;
        }
        let Some(found) = vector(id)? else {
            continue;
        };
        if chosen
            .iter()
            .all(|(_, other)| similarity.distance(&found, other) > distance)
        {
            chosen.push((id, found));
        } else {
            skipped.push(id);
        }
    }
    let mut out: Vec<u128> = chosen.into_iter().map(|(id, _)| id).collect();
    out.extend(skipped.into_iter().take(m.saturating_sub(out.len())));
    Ok(out)
}

/// [`Space::prune`] over vectors from `vector`.
fn prune_from(
    base: u128,
    links: &[u128],
    m: usize,
    similarity: Similarity,
    vector: &mut dyn FnMut(u128) -> Result<Option<Arc<[f32]>>>,
) -> Result<Vec<u128>> {
    let Some(base_vector) = vector(base)? else {
        return Ok(Vec::new());
    };
    let mut scored = Vec::new();
    for &id in links {
        if id == base {
            continue;
        }
        if let Some(other) = vector(id)? {
            scored.push(Scored(similarity.distance(&base_vector, &other), id));
        }
    }
    scored.sort();
    scored.dedup_by_key(|item| item.1);
    select_from(&scored, m, similarity, vector)
}

/// Plans each new vector of `space` on a snapshot, on several threads, then
/// writes the plans in order.
fn plan_and_apply(
    tx: &WriteTransaction,
    cache: &mut Cache,
    database: &crate::db::Gate,
    space: &str,
    items: &[(u128, Arc<[f32]>)],
) -> Result<()> {
    let meta = {
        let table = tx.open_table(VECTOR_META).map_err(storage)?;
        read_meta(&table, space)?
            .ok_or_else(|| Error::Storage(format!("vector metadata missing for {space:?}")))?
    };
    let (similarity, m, ef) = (meta.similarity, meta.m, meta.ef_construction);
    let removed: IdSet<u128> = cache.removed.get(space).cloned().unwrap_or_default();
    let new: IdMap<u128, Arc<[f32]>> = items.iter().cloned().collect();
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .saturating_sub(1)
        .min(items.len())
        .max(1);
    let budget = cache.budget / threads;
    let dimension = items
        .first()
        .map_or(meta.dimension, |(_, vector)| vector.len());
    let numbers = cache.numbers.clone();
    let quantized_cache = cache.quantized.clone();
    // The numbers the new vectors got in this transaction: planning stores
    // the lists it plans with them.
    let new_numbers: IdMap<u128, u32> = if meta.numbered {
        let known = &cache.namespace(space).numbers;
        items
            .iter()
            .filter_map(|(id, _)| known.get(id).map(|number| (*id, *number)))
            .collect()
    } else {
        IdMap::default()
    };
    let context = Planning {
        items,
        space,
        similarity,
        m,
        levels: meta.levels(),
        ef,
        removed: &removed,
        new: &new,
        numbers: &numbers,
        quantized: &quantized_cache,
        numbered: meta.numbered,
        new_numbers: &new_numbers,
    };

    // The writer's part: each plan's lists, checked against what changed
    // since its snapshot, written in the order of the new vectors.
    let writing = writing_resolver(tx, cache, space, &meta)?;
    let mut apply = Apply {
        space,
        similarity,
        m,
        numbered: meta.numbered,
        tx,
        resolve: writing.as_ref().map(|w| w as &dyn crate::vnumbers::Resolve),
        vectors: tx.open_table(VECTORS).map_err(storage)?,
        links: tx.open_table(HNSW_LINKS).map_err(storage)?,
        meta_table: tx.open_table(VECTOR_META).map_err(storage)?,
        cache: cache.namespace(space),
        new: &new,
        removed: &removed,
        untouched: removed.is_empty(),
        written: HashSet::default(),
    };

    // Each thread plans every `threads`-th vector on its own snapshot: all
    // see the same commit, as this transaction holds the only writer, and
    // none sees what the writer does meanwhile. The writer applies each
    // plan as soon as those before it are applied, while the threads plan
    // the next ones: the same lists, in the same order, as applying them
    // all after planning, without waiting for the last plan.
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (sender, receiver) = std::sync::mpsc::channel::<Result<(usize, Plan)>>();
    std::thread::scope(|scope| -> Result<()> {
        let handles: Vec<_> = (0..threads)
            .map(|first| {
                let (context, stop, sender) = (&context, &stop, sender.clone());
                scope.spawn(move || {
                    let planned = (|| -> Result<()> {
                        let read = database.begin_read().map_err(storage)?;
                        let vectors = read.open_table(VECTORS).map_err(storage)?;
                        let quantized = read.open_table(VECTORS_Q8).map_err(storage)?;
                        let links = read.open_table(HNSW_LINKS).map_err(storage)?;
                        let snapshot_meta = {
                            let table = read.open_table(VECTOR_META).map_err(storage)?;
                            read_meta(&table, context.space)?
                        };
                        let entry = snapshot_meta.as_ref().and_then(|meta| meta.entry);
                        let ids = match read.open_table(crate::vnumbers::VECTOR_IDS) {
                            Ok(table) => Some(table),
                            Err(redb::TableError::TableDoesNotExist(_)) => None,
                            Err(error) => return Err(storage(error)),
                        };
                        let snapshot_resolver = match &snapshot_meta {
                            Some(meta) if meta.numbered => Some(crate::vnumbers::Snapshot::new(
                                context.numbers,
                                context.space,
                                meta.epoch,
                                ids.as_ref(),
                                true,
                            )?),
                            _ => None,
                        };
                        let resolve = snapshot_resolver
                            .as_ref()
                            .map(|r| r as &dyn crate::vnumbers::Resolve);
                        // The snapshot is committed: its quantized vectors may
                        // come from, and go to, what every reader keeps.
                        let shared = snapshot_meta
                            .as_ref()
                            .and_then(|meta| context.quantized.space(context.space, meta));
                        let mut local = NamespaceCache::new(budget);
                        for at in (first..context.items.len()).step_by(threads) {
                            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                            // Kept to the thread's share of the budget:
                            // unchecked, each thread kept every vector and
                            // list it visited, a large part of the graph per
                            // batch.
                            local.trim(dimension);
                            let plan = context.plan(
                                at,
                                entry,
                                &vectors,
                                &quantized,
                                &links,
                                &mut local,
                                resolve,
                                shared.as_deref(),
                            )?;
                            if sender.send(Ok((at, plan))).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = planned {
                        let _ = sender.send(Err(error));
                    }
                })
            })
            .collect();
        drop(sender);

        let mut waiting: Vec<Option<Plan>> = (0..items.len()).map(|_| None).collect();
        let mut next = 0;
        let mut applied = Ok(());
        // Until every plan is applied, or a thread stops (an error, or a
        // panic that drops its sender).
        while next < items.len() {
            let Ok(received) = receiver.recv() else {
                break;
            };
            let step = received.and_then(|(at, plan)| {
                waiting[at] = Some(plan);
                while let Some(plan) = waiting.get_mut(next).and_then(Option::take) {
                    apply.plan(plan)?;
                    next += 1;
                }
                Ok(())
            });
            if let Err(error) = step {
                applied = Err(error);
                break;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(receiver);
        let mut panicked = false;
        for handle in handles {
            panicked |= handle.join().is_err();
        }
        applied?;
        if panicked {
            return Err(Error::Storage("planning a vector panicked".into()));
        }
        if next < items.len() {
            return Err(Error::Storage(
                "planning stopped before the last vector".into(),
            ));
        }
        Ok(())
    })
}

/// The writer's part of [`plan_and_apply`]: what applying the plans of one
/// space's new vectors, in order, needs and keeps.
struct Apply<'a, 'tx> {
    space: &'a str,
    similarity: Similarity,
    m: usize,
    numbered: bool,
    tx: &'tx WriteTransaction,
    resolve: Option<&'a dyn crate::vnumbers::Resolve>,
    vectors: redb::Table<'tx, RecordKey, &'static [u8]>,
    links: redb::Table<'tx, LinkKey, &'static [u8]>,
    meta_table: redb::Table<'tx, &'static str, &'static [u8]>,
    cache: &'a mut NamespaceCache,
    new: &'a IdMap<u128, Arc<[f32]>>,
    removed: &'a IdSet<u128>,
    /// No removals in this transaction (they reconnect neighbors): the
    /// space's lists were still the snapshot's when applying started.
    untouched: bool,
    /// The lists written so far.
    written: HashSet<(u128, u8), IdHash>,
}

impl Apply<'_, '_> {
    /// Whether a node a plan names still has its vector. Plans name only
    /// new vectors (still stored: see `flush`) and vectors of the snapshot
    /// that this transaction did not remove, and nothing has changed them
    /// since: answered from memory, not by reading (and decoding) each
    /// vector.
    fn present(&self, other: u128) -> bool {
        self.new.contains_key(&other) || !self.removed.contains(&other)
    }

    /// Writes the lists of one plan, checked against what changed since its
    /// snapshot.
    fn plan(&mut self, mut plan: Plan) -> Result<()> {
        let (space, m, id) = (self.space, self.m, plan.id);
        for layer in 0..=plan.level {
            let max = max_links(layer, m);
            // Each list to write, and its bytes when planning stored it.
            let mut writes: Vec<(u128, Vec<u128>, Option<Vec<u8>>)> = Vec::new();
            {
                let own_planned: Vec<u128> = plan.own[layer as usize]
                    .iter()
                    .copied()
                    .filter(|other| self.present(*other))
                    .collect();
                let gains: Vec<(Gain, bool)> = std::mem::take(&mut plan.gains[layer as usize])
                    .into_iter()
                    .filter(|gain| self.present(gain.0))
                    .map(|gain| {
                        // A list not written since the snapshot is the one
                        // its plan saw: no need to read it again to compare.
                        let unchanged = gain.1.is_some()
                            && self.untouched
                            && !self.written.contains(&(gain.0, layer));
                        (gain, unchanged)
                    })
                    .collect();
                let mut live = Space {
                    ns: space,
                    similarity: self.similarity,
                    vectors: &self.vectors,
                    links: &self.links,
                    cache: Some(&mut *self.cache),
                    quantized: false,
                    shared: None,
                    resolve: self.resolve,
                    found: IdMap::default(),
                };
                // Its own list, with what earlier new vectors already linked
                // to it.
                let current = live.links(id, layer)?;
                let mut own = own_planned;
                if !current.is_empty() {
                    for &other in current.iter() {
                        if !own.contains(&other) {
                            own.push(other);
                        }
                    }
                    if own.len() > max {
                        own = live.prune(id, &own, max)?;
                    }
                }
                writes.push((id, own, None));
                // Each neighbor that gains it: the planned list when the
                // neighbor's list is still the snapshot's, else worked out
                // again from its list as it is now.
                for ((neighbor, snapshot, planned, stored), unchanged) in gains {
                    if unchanged {
                        writes.push((neighbor, planned, stored));
                        continue;
                    }
                    let current = live.links(neighbor, layer)?;
                    let list = match snapshot {
                        Some(snapshot) if snapshot == current => planned,
                        _ => {
                            let mut list = current.to_vec();
                            if !list.contains(&id) {
                                list.push(id);
                            }
                            if list.len() > max {
                                list = live.prune(neighbor, &list, max)?;
                            }
                            list
                        }
                    };
                    writes.push((neighbor, list, None));
                }
            }
            for (node, list, stored) in writes {
                let bytes = match stored {
                    Some(bytes) => {
                        // Learned, as reading the list would have taught
                        // them: a later change to it stores them again.
                        let numbers = crate::vnumbers::numbers_of(&bytes);
                        for (node, number) in list.iter().zip(numbers) {
                            self.cache.numbers.entry(*node).or_insert(number);
                        }
                        bytes
                    }
                    None => stored_list(
                        self.tx,
                        space,
                        self.numbered,
                        &list,
                        &mut self.cache.numbers,
                    )?,
                };
                self.links
                    .insert((space, node, layer), bytes.as_slice())
                    .map_err(storage)?;
                self.cache.links.insert((node, layer), list.into());
                self.written.insert((node, layer));
            }
        }
        let mut meta = read_meta(&self.meta_table, space)?
            .ok_or_else(|| Error::Storage(format!("vector metadata missing for {space:?}")))?;
        if meta
            .entry
            .is_none_or(|entry| plan.level > level_of(entry, meta.levels()))
        {
            meta.entry = Some(NodeId::from_u128(id));
            self.meta_table
                .insert(space, encode(&meta)?.as_slice())
                .map_err(storage)?;
        }
        Ok(())
    }
}

/// What planning the new vectors of one space shares.
struct Planning<'a> {
    items: &'a [(u128, Arc<[f32]>)],
    space: &'a str,
    similarity: Similarity,
    m: usize,
    levels: Levels,
    ef: usize,
    /// Ids whose vector this transaction removed or replaced.
    removed: &'a IdSet<u128>,
    /// The new vectors, by id.
    new: &'a IdMap<u128, Arc<[f32]>>,
    numbers: &'a crate::vnumbers::Cache,
    /// Quantized vectors kept for every reader.
    quantized: &'a QuantizedCache,
    /// The space stores its lists by number, and the numbers of the new
    /// vectors.
    numbered: bool,
    new_numbers: &'a IdMap<u128, u32>,
}

impl Planning<'_> {
    /// The plan of `items[at]`: its neighbors among the snapshot's graph
    /// (the vectors this transaction removed or replaced left out) and the
    /// other new vectors, compared one by one, chosen as an insert chooses
    /// them; and the lists of the neighbors that gain it.
    ///
    /// The snapshot's graph is walked with the quantized vectors, as a
    /// search walks it, and the candidates each layer finds are scored
    /// again with the exact ones before the neighbors are chosen.
    #[allow(clippy::too_many_arguments)]
    fn plan<V, L>(
        &self,
        at: usize,
        entry: Option<NodeId>,
        vectors: &V,
        quantized: &V,
        links: &L,
        local: &mut NamespaceCache,
        resolve: Option<&dyn crate::vnumbers::Resolve>,
        shared: Option<&SpaceQuantized>,
    ) -> Result<Plan>
    where
        V: ReadableTable<RecordKey, &'static [u8]>,
        L: ReadableTable<LinkKey, &'static [u8]>,
    {
        let (id, query) = (self.items[at].0, self.items[at].1.clone());
        let (similarity, m) = (self.similarity, self.m);
        let levels = self.levels;
        let level = level_of(NodeId::from_u128(id), levels);
        let mut found: Vec<Vec<Scored>> = vec![Vec::new(); level as usize + 1];
        if let Some(entry) = entry {
            let mut walk = Space {
                ns: self.space,
                similarity,
                vectors: quantized,
                links,
                cache: Some(&mut *local),
                quantized: true,
                shared,
                resolve,
                found: IdMap::default(),
            };
            let entry_level = level_of(entry, levels);
            let top = level.min(entry_level);
            let mut entries = walk.descend(&query, entry, entry_level, top)?;
            for layer in (0..=top).rev() {
                let layer_found = walk.search_layer(&query, &entries, self.ef, layer)?;
                found[layer as usize] = layer_found
                    .iter()
                    .copied()
                    .filter(|Scored(_, other)| {
                        *other != id
                            && !self.removed.contains(other)
                            && !self.new.contains_key(other)
                    })
                    .collect();
                entries = layer_found;
            }
            // A walk by number learns the numbers of what it found: the
            // lists of this plan are stored with them.
            for (other, number) in std::mem::take(&mut walk.found) {
                local.numbers.insert(other, number);
                local.ids.insert(number, other);
            }
        }
        let mut snapshot = Space {
            ns: self.space,
            similarity,
            vectors,
            links,
            cache: Some(local),
            quantized: false,
            shared: None,
            resolve,
            found: IdMap::default(),
        };
        for layer_found in &mut found {
            let mut exact = Vec::with_capacity(layer_found.len());
            for &Scored(_, other) in layer_found.iter() {
                if let Some(vector) = snapshot.vector(other)? {
                    exact.push(Scored(similarity.distance(&query, &vector), other));
                }
            }
            *layer_found = exact;
        }
        let mut own = Vec::with_capacity(level as usize + 1);
        let mut gains = Vec::with_capacity(level as usize + 1);
        for layer in 0..=level {
            let mut candidates = std::mem::take(&mut found[layer as usize]);
            for (other, other_vector) in self.items {
                if *other != id && level_of(NodeId::from_u128(*other), levels) >= layer {
                    candidates.push(Scored(similarity.distance(&query, other_vector), *other));
                }
            }
            candidates.sort();
            let mut seen = IdSet::default();
            candidates.retain(|Scored(_, other)| seen.insert(*other));
            candidates.truncate(self.ef);
            let chosen = select_from(&candidates, m, similarity, &mut |other| {
                self.vector(&mut snapshot, other)
            })?;
            let max = max_links(layer, m);
            let mut layer_gains = Vec::with_capacity(chosen.len());
            for &neighbor in &chosen {
                if self.new.contains_key(&neighbor) {
                    layer_gains.push((neighbor, None, Vec::new(), None));
                    continue;
                }
                let before = snapshot.links(neighbor, layer)?;
                let mut list = before.to_vec();
                list.push(id);
                if list.len() > max {
                    list = prune_from(neighbor, &list, max, similarity, &mut |other| {
                        self.vector(&mut snapshot, other)
                    })?;
                }
                let stored = self.stored(&list, snapshot.cache.as_deref());
                layer_gains.push((neighbor, Some(before), list, stored));
            }
            own.push(chosen);
            gains.push(layer_gains);
        }
        Ok(Plan {
            id,
            level,
            own,
            gains,
        })
    }

    /// `list` as stored, when the numbers of all its nodes are known: read
    /// from the snapshot's lists (`local`) or given to new vectors.
    fn stored(&self, list: &[u128], local: Option<&NamespaceCache>) -> Option<Vec<u8>> {
        if !self.numbered {
            return None;
        }
        let local = local?;
        let mut numbers = Vec::with_capacity(list.len());
        for id in list {
            numbers.push(*local.numbers.get(id).or_else(|| self.new_numbers.get(id))?);
        }
        Some(crate::vnumbers::list_bytes(&numbers))
    }

    /// A vector as the transaction has it: a new one, none for one it
    /// removed, else the snapshot's.
    fn vector<V, L>(&self, snapshot: &mut Space<'_, V, L>, id: u128) -> Result<Option<Arc<[f32]>>>
    where
        V: ReadableTable<RecordKey, &'static [u8]>,
        L: ReadableTable<LinkKey, &'static [u8]>,
    {
        if let Some(fresh) = self.new.get(&id) {
            return Ok(Some(fresh.clone()));
        }
        if self.removed.contains(&id) {
            return Ok(None);
        }
        snapshot.vector(id)
    }
}

/// Removes the vector of `node` and reconnects its neighbors. Returns whether
/// there was one.
pub(crate) fn remove(
    tx: &WriteTransaction,
    cache: &mut Cache,
    ns: &str,
    node: NodeId,
) -> Result<bool> {
    let id = node.as_u128();
    let mut vectors = tx.open_table(VECTORS).map_err(storage)?;
    tx.open_table(VECTORS_Q8)
        .map_err(storage)?
        .remove((ns, id))
        .map_err(storage)?;
    if vectors.remove((ns, id)).map_err(storage)?.is_none() {
        return Ok(false);
    }
    // Not linked yet, it leaves the queue; a snapshot keeps the old vector.
    cache
        .pending
        .retain(|(space, other, _)| !(*other == id && space == ns));
    cache.removed.entry(ns.to_owned()).or_default().insert(id);
    let waiting: HashSet<u128> = cache
        .pending
        .iter()
        .filter(|(space, _, _)| space == ns)
        .map(|(_, other, _)| *other)
        .collect();
    let space_meta = {
        let table = tx.open_table(VECTOR_META).map_err(storage)?;
        read_meta(&table, ns)?
    };
    let (similarity, m) = space_meta
        .as_ref()
        .map_or((Similarity::Cosine, DEFAULT_M), |meta| {
            (meta.similarity, meta.m)
        });
    let levels = space_meta
        .as_ref()
        .map_or_else(Levels::default, VectorMeta::levels);
    let numbered = space_meta.as_ref().is_some_and(|meta| meta.numbered);
    let writing = match &space_meta {
        Some(meta) => writing_resolver(tx, cache, ns, meta)?,
        None => None,
    };
    let resolve = writing.as_ref().map(|w| w as &dyn crate::vnumbers::Resolve);
    let cache = cache.namespace(ns);
    cache.vectors.insert(id, None);
    let mut links = tx.open_table(HNSW_LINKS).map_err(storage)?;
    let mut repaired = 0u64;
    for layer in 0..=level_of(node, levels) {
        let own = match links.remove((ns, id, layer)).map_err(storage)? {
            Some(guard) => match resolve {
                Some(resolve) => crate::vnumbers::ids_of(guard.value(), resolve)?,
                None => bytes_links(guard.value()),
            },
            None => Vec::new(),
        };
        cache.links.remove(&(id, layer));
        let mut space = Space {
            ns,
            similarity,
            vectors: &vectors,
            links: &links,
            cache: Some(&mut *cache),
            quantized: false,
            shared: None,
            resolve,
            found: IdMap::default(),
        };
        // Who to repair: the removed node's neighbors, and the nodes two hops
        // away that link to it (links are not symmetric, and a link left
        // pointing at a removed node is a lost slot). Nodes removed earlier
        // (dangling ids) are skipped: they have no vector, and writing a
        // list for them would leave links without a vector.
        let mut repair: Vec<u128> = Vec::new();
        let mut seen: HashSet<u128> = HashSet::from([id]);
        for &neighbor in &own {
            if seen.insert(neighbor) && space.vector(neighbor)?.is_some() {
                repair.push(neighbor);
            }
        }
        let direct = repair.len();
        for at in 0..direct {
            let neighbor = repair[at];
            for &other in space.links(neighbor, layer)?.iter() {
                if seen.insert(other)
                    && space.links(other, layer)?.contains(&id)
                    && space.vector(other)?.is_some()
                {
                    repair.push(other);
                }
            }
        }
        let live_own: Vec<u128> = own
            .iter()
            .copied()
            .filter(|n| repair[..direct].contains(n))
            .collect();
        let mut updates = Vec::new();
        for (at, &neighbor) in repair.iter().enumerate() {
            // Candidates: its links, the removed node's links, and, for the
            // removed node's own neighbors, a search from where they are, so
            // that repairs reach past the neighborhood and do not close it
            // into an island.
            let mut candidates: Vec<u128> = space
                .links(neighbor, layer)?
                .iter()
                .copied()
                .filter(|other| *other != id)
                .collect();
            candidates.extend(live_own.iter().copied().filter(|other| *other != neighbor));
            if at < direct
                && let Some(vector) = space.vector(neighbor)?
            {
                let mut entries = Vec::new();
                for &start in candidates.iter().take(m) {
                    if let Some(distance) = space.distance(&vector, start)? {
                        entries.push(Scored(distance, start));
                    }
                }
                if !entries.is_empty() {
                    let found = space.search_layer(&vector, &entries, REPAIR_EF, layer)?;
                    candidates.extend(found.into_iter().map(|Scored(_, other)| other));
                }
            }
            updates.push((
                neighbor,
                space.prune(neighbor, &candidates, max_links(layer, m))?,
            ));
        }
        // A neighbor that only the removed node linked to would be lost to
        // every search: if neither a repaired list nor its own neighbors
        // link back to it, its closest neighbor does.
        for &orphan in &live_own {
            let repaired = |updates: &[(u128, Vec<u128>)]| {
                updates.iter().any(|(_, list)| list.contains(&orphan))
            };
            let Some(own_list) = updates
                .iter()
                .find(|(node, _)| *node == orphan)
                .map(|(_, list)| list.clone())
            else {
                continue;
            };
            if repaired(&updates) {
                continue;
            }
            let mut linked = false;
            for &other in &own_list {
                if space.links(other, layer)?.contains(&orphan) {
                    linked = true;
                    break;
                }
            }
            if linked {
                continue;
            }
            let Some(&closest) = own_list.first() else {
                continue;
            };
            let mut list: Vec<u128> = match updates.iter().find(|(node, _)| *node == closest) {
                Some((_, list)) => list.clone(),
                None => space.links(closest, layer)?.to_vec(),
            };
            if list.len() >= max_links(layer, m) {
                // Make room by dropping its farthest link.
                list = space.prune(closest, &list, max_links(layer, m) - 1)?;
            }
            list.push(orphan);
            updates.retain(|(node, _)| *node != closest);
            updates.push((closest, list));
        }
        repaired += updates.len() as u64;
        for (neighbor, list) in updates {
            let bytes = stored_list(tx, ns, numbered, &list, &mut cache.numbers)?;
            links
                .insert((ns, neighbor, layer), bytes.as_slice())
                .map_err(storage)?;
            cache.links.insert((neighbor, layer), list.into());
        }
    }

    let mut meta_table = tx.open_table(VECTOR_META).map_err(storage)?;
    let mut meta = read_meta(&meta_table, ns)?
        .ok_or_else(|| Error::Storage(format!("vector metadata missing for {ns:?}")))?;
    meta.count = meta.count.saturating_sub(1);
    meta.removed += 1;
    meta.repaired += repaired;
    if meta.entry == Some(node) {
        // Vectors waiting to be linked cannot lead a search anywhere yet.
        meta.entry = highest_node(&vectors, ns, levels, &waiting)?;
    }
    meta_table
        .insert(ns, encode(&meta)?.as_slice())
        .map_err(storage)?;
    Ok(true)
}

/// A list as `space` stores it: numbers (each node of a numbered space has
/// one from its first insert on) or ids.
fn stored_list(
    tx: &WriteTransaction,
    space: &str,
    numbered: bool,
    list: &[u128],
    known: &mut IdMap<u128, u32>,
) -> Result<Vec<u8>> {
    if !numbered {
        return Ok(links_bytes(list));
    }
    let mut numbers = Vec::with_capacity(list.len());
    for id in list {
        let number = crate::vnumbers::existing_number(tx, space, *id, known)?.ok_or_else(|| {
            Error::Storage(format!(
                "node {} has no number in {}",
                NodeId::from_u128(*id),
                describe_space(space)
            ))
        })?;
        numbers.push(number);
    }
    Ok(crate::vnumbers::list_bytes(&numbers))
}

/// How a write reads a numbered space's lists (`None`: the space keeps ids).
fn writing_resolver<'a>(
    tx: &'a WriteTransaction,
    cache: &Cache,
    space: &'a str,
    meta: &VectorMeta,
) -> Result<Option<crate::vnumbers::Writing<'a>>> {
    if !meta.numbered {
        return Ok(None);
    }
    crate::vnumbers::Writing::new(tx, &cache.numbers, space, meta.epoch).map(Some)
}

/// What reads a space's graph needs: its links, and how numbers map back
/// to nodes in numbered spaces.
pub(crate) struct Graph<'a, L, I> {
    pub(crate) links: &'a L,
    pub(crate) ids: Option<&'a I>,
    pub(crate) numbers: &'a crate::vnumbers::Cache,
    /// Read from a committed snapshot (what it resolves may be cached).
    pub(crate) committed: bool,
    /// Quantized vectors kept for every reader, used when `committed`.
    pub(crate) quantized: Option<&'a QuantizedCache>,
}

impl<L, I> Graph<'_, L, I>
where
    I: ReadableTable<(&'static str, u32), u128>,
{
    fn resolver<'b>(
        &'b self,
        space: &'b str,
        meta: &VectorMeta,
    ) -> Result<Option<crate::vnumbers::Snapshot<'b, I>>> {
        if !meta.numbered {
            return Ok(None);
        }
        crate::vnumbers::Snapshot::new(self.numbers, space, meta.epoch, self.ids, self.committed)
            .map(Some)
    }
}

/// The node with the highest level in the namespace (the new entry point).
fn highest_node(
    vectors: &impl ReadableTable<RecordKey, &'static [u8]>,
    ns: &str,
    levels: Levels,
    waiting: &HashSet<u128>,
) -> Result<Option<NodeId>> {
    let mut best: Option<(u8, NodeId)> = None;
    for item in vectors.range((ns, 0u128)..).map_err(storage)? {
        let (key, _) = item.map_err(storage)?;
        let (key_ns, id) = key.value();
        if key_ns != ns {
            break;
        }
        if waiting.contains(&id) {
            continue;
        }
        let node = NodeId::from_u128(id);
        let level = level_of(node, levels);
        if best.is_none_or(|(top, _)| level > top) {
            best = Some((level, node));
        }
    }
    Ok(best.map(|(_, node)| node))
}

/// What names a space in messages: a namespace, or an index of one.
fn describe_space(space: &str) -> String {
    match space.split_once('\0') {
        Some((ns, index)) => format!("vector index {index:?} of {ns:?}"),
        None => format!("namespace {space:?}"),
    }
}

/// The `limit` nodes most similar to `query`, best first. `ef` is the size of
/// the candidate list on layer 0: higher is slower and more accurate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search<L, I>(
    vectors: &impl ReadableTable<RecordKey, &'static [u8]>,
    quantized: &impl ReadableTable<RecordKey, &'static [u8]>,
    links: &Graph<'_, L, I>,
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    ns: &str,
    query: &[f32],
    limit: usize,
    ef: usize,
) -> Result<Vec<Hit>>
where
    L: ReadableTable<LinkKey, &'static [u8]>,
    I: ReadableTable<(&'static str, u32), u128>,
{
    search_with(
        vectors,
        quantized,
        links,
        meta,
        ns,
        query,
        limit,
        ef,
        &mut |_| Ok(true),
    )
}

/// [`search`] keeping only the nodes `keep` accepts, decided during the
/// walk.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_with<L, I>(
    vectors: &impl ReadableTable<RecordKey, &'static [u8]>,
    quantized: &impl ReadableTable<RecordKey, &'static [u8]>,
    links: &Graph<'_, L, I>,
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    ns: &str,
    query: &[f32],
    limit: usize,
    ef: usize,
    keep: &mut dyn FnMut(u128) -> Result<bool>,
) -> Result<Vec<Hit>>
where
    L: ReadableTable<LinkKey, &'static [u8]>,
    I: ReadableTable<(&'static str, u32), u128>,
{
    let Some(meta) = read_meta(meta, ns)? else {
        return Ok(Vec::new());
    };
    let Some(entry) = meta.entry else {
        return Ok(Vec::new());
    };
    if query.len() != meta.dimension {
        return Err(Error::Invalid(format!(
            "{} stores vectors of dimension {}, got {}",
            describe_space(ns),
            meta.dimension,
            query.len()
        )));
    }
    let similarity = meta.similarity;
    let query = similarity.prepare(query)?;
    // Walk the graph with the quantized vectors…
    let resolver = links.resolver(ns, &meta)?;
    let shared = match links.quantized {
        Some(cache) if links.committed => cache.space(ns, &meta),
        _ => None,
    };
    let mut space = Space {
        ns,
        similarity,
        vectors: quantized,
        links: links.links,
        cache: None,
        quantized: true,
        shared: shared.as_deref(),
        resolve: resolver
            .as_ref()
            .map(|r| r as &dyn crate::vnumbers::Resolve),
        found: IdMap::default(),
    };
    let entries = space.descend(&query, entry, level_of(entry, meta.levels()), 0)?;
    let found = space.search_layer_with(&query, &entries, ef.max(limit), 0, keep)?;
    // …then rescore the candidates with the exact ones.
    let mut exact = Vec::with_capacity(found.len());
    for Scored(_, id) in found {
        if let Some(guard) = vectors.get((ns, id)).map_err(storage)? {
            exact.push(Scored(
                distance_bytes(similarity, &query, guard.value(), false),
                id,
            ));
        }
    }
    exact.sort();
    Ok(exact
        .into_iter()
        .take(limit)
        .map(|Scored(distance, id)| Hit {
            node: NodeId::from_u128(id),
            score: similarity.score(distance),
        })
        .collect())
}

/// The `limit` of `ids` closest to `query`, scored exactly from their
/// stored vectors (ids without one are left out): what a filter that few
/// nodes pass asks for, cheaper than a walk.
pub(crate) fn rank_ids(
    vectors: &impl ReadableTable<RecordKey, &'static [u8]>,
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    ns: &str,
    query: &[f32],
    ids: &[u128],
    limit: usize,
) -> Result<Vec<Hit>> {
    let Some(meta) = read_meta(meta, ns)? else {
        return Ok(Vec::new());
    };
    if query.len() != meta.dimension {
        return Err(Error::Invalid(format!(
            "{} stores vectors of dimension {}, got {}",
            describe_space(ns),
            meta.dimension,
            query.len()
        )));
    }
    let similarity = meta.similarity;
    let query = similarity.prepare(query)?;
    let mut best: BinaryHeap<Scored> = BinaryHeap::new();
    for &id in ids {
        let Some(guard) = vectors.get((ns, id)).map_err(storage)? else {
            continue;
        };
        best.push(Scored(
            distance_bytes(similarity, &query, guard.value(), false),
            id,
        ));
        if best.len() > limit {
            best.pop();
        }
    }
    Ok(best
        .into_sorted_vec()
        .into_iter()
        .map(|Scored(distance, id)| Hit {
            node: NodeId::from_u128(id),
            score: similarity.score(distance),
        })
        .collect())
}

/// Checks the vector index of a namespace: vectors, metadata and links.
/// Returns the number of vectors, of dangling links, and of vectors that
/// cannot be reached from the entry point on layer 0 (searches can never
/// return them; a few appear as the graph changes, and compacting the
/// namespace reconnects them).
pub(crate) fn check<L, I>(
    vectors: &impl ReadableTable<RecordKey, &'static [u8]>,
    graph: &Graph<'_, L, I>,
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    ns: &str,
    nodes: &HashSet<u128>,
    problems: &mut Vec<String>,
) -> Result<(u64, u64, u64)>
where
    L: ReadableTable<LinkKey, &'static [u8]>,
    I: ReadableTable<(&'static str, u32), u128>,
{
    let links = graph.links;
    let meta = read_meta(meta, ns)?;
    let resolver = match &meta {
        Some(meta) => graph.resolver(ns, meta)?,
        None => None,
    };
    let decode = |bytes: &[u8]| -> Result<Vec<u128>> {
        match &resolver {
            Some(resolver) => crate::vnumbers::ids_of(bytes, resolver),
            None => Ok(bytes_links(bytes)),
        }
    };
    let mut ids = HashSet::new();
    for item in vectors.range((ns, 0u128)..).map_err(storage)? {
        let (key, value) = item.map_err(storage)?;
        let (key_ns, id) = key.value();
        if key_ns != ns {
            break;
        }
        ids.insert(id);
        let node = NodeId::from_u128(id);
        if !nodes.contains(&id) {
            problems.push(format!("vector of missing node {node}"));
        }
        let vector = bytes_vector(value.value());
        if let Some(meta) = &meta
            && vector.len() != meta.dimension
        {
            problems.push(format!(
                "vector of node {node} has dimension {}, expected {}",
                vector.len(),
                meta.dimension
            ));
        }
        let norm = dot(&vector, &vector).sqrt();
        let normalized = meta
            .as_ref()
            .is_none_or(|meta| meta.similarity == Similarity::Cosine);
        if normalized && (norm - 1.0).abs() > 1e-3 {
            problems.push(format!(
                "vector of node {node} is not normalized (norm {norm})"
            ));
        }
    }
    let count = ids.len() as u64;
    match &meta {
        None if count > 0 => problems.push(format!("{count} vectors but no vector metadata")),
        None => {}
        Some(meta) => {
            if meta.count != count {
                problems.push(format!(
                    "vector metadata counts {}, found {count}",
                    meta.count
                ));
            }
            match meta.entry {
                None if count > 0 => {
                    problems.push("vectors exist but there is no entry point".into())
                }
                Some(entry) if !ids.contains(&entry.as_u128()) => {
                    problems.push(format!("entry point {entry} has no vector"))
                }
                _ => {}
            }
        }
    }

    let mut dangling = 0u64;
    for item in links.range((ns, 0u128, 0u8)..).map_err(storage)? {
        let (key, value) = item.map_err(storage)?;
        let (key_ns, id, layer) = key.value();
        if key_ns != ns {
            break;
        }
        let node = NodeId::from_u128(id);
        if !ids.contains(&id) {
            problems.push(format!(
                "links of node {node} without a vector, layer {layer}"
            ));
        }
        if layer
            > level_of(
                node,
                meta.as_ref()
                    .map_or_else(Levels::default, VectorMeta::levels),
            )
        {
            problems.push(format!(
                "links of node {node} on layer {layer}, above its level"
            ));
        }
        dangling += decode(value.value())?
            .iter()
            .filter(|neighbor| !ids.contains(neighbor))
            .count() as u64;
    }

    let mut unreachable = 0;
    if let Some(entry) = meta.as_ref().and_then(|meta| meta.entry)
        && ids.contains(&entry.as_u128())
    {
        let mut seen = HashSet::from([entry.as_u128()]);
        let mut stack = vec![entry.as_u128()];
        while let Some(id) = stack.pop() {
            let neighbors = match links.get((ns, id, 0u8)).map_err(storage)? {
                Some(guard) => decode(guard.value())?,
                None => Vec::new(),
            };
            for neighbor in neighbors {
                if ids.contains(&neighbor) && seen.insert(neighbor) {
                    stack.push(neighbor);
                }
            }
        }
        unreachable = count.saturating_sub(seen.len() as u64);
    }
    Ok((count, dangling, unreachable))
}

/// Estimates recall@10 of searches with `ef`: the vectors of `sample` nodes
/// spread over the namespace are the queries, and exact answers come from
/// one pass over every vector. `None` when there are no vectors.
pub(crate) fn estimate_recall<L, I>(
    vectors: &impl ReadableTable<RecordKey, &'static [u8]>,
    quantized: &impl ReadableTable<RecordKey, &'static [u8]>,
    links: &Graph<'_, L, I>,
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    ns: &str,
    sample: usize,
    ef: usize,
) -> Result<Option<f64>>
where
    L: ReadableTable<LinkKey, &'static [u8]>,
    I: ReadableTable<(&'static str, u32), u128>,
{
    let Some(info) = read_meta(meta, ns)? else {
        return Ok(None);
    };
    if info.count == 0 || sample == 0 {
        return Ok(None);
    }
    let step = (info.count as usize / sample).max(1);
    let mut queries: Vec<(u128, Vec<f32>)> = Vec::new();
    for (at, item) in vectors.range((ns, 0u128)..).map_err(storage)?.enumerate() {
        let (key, value) = item.map_err(storage)?;
        if key.value().0 != ns || queries.len() == sample {
            break;
        }
        if at % step == 0 {
            queries.push((key.value().1, bytes_vector(value.value())));
        }
    }
    // The exact 10 nearest of each query, in one pass (the query itself
    // excluded, as searches return it first).
    let mut best: Vec<BinaryHeap<Reverse<Scored>>> = vec![BinaryHeap::new(); queries.len()];
    for item in vectors.range((ns, 0u128)..).map_err(storage)? {
        let (key, value) = item.map_err(storage)?;
        if key.value().0 != ns {
            break;
        }
        let id = key.value().1;
        for ((query_id, query), heap) in queries.iter().zip(best.iter_mut()) {
            if *query_id == id {
                continue;
            }
            let similarity = dot_bytes(query, value.value());
            heap.push(Reverse(Scored(similarity, id)));
            if heap.len() > 10 {
                heap.pop();
            }
        }
    }
    let mut found = 0usize;
    let mut total = 0usize;
    for ((query_id, query), heap) in queries.iter().zip(best) {
        let truth: HashSet<u128> = heap.into_iter().map(|Reverse(Scored(_, id))| id).collect();
        let hits = search(vectors, quantized, links, meta, ns, query, 11, ef)?;
        found += hits
            .iter()
            .filter(|hit| hit.node.as_u128() != *query_id && truth.contains(&hit.node.as_u128()))
            .take(10)
            .count();
        total += truth.len();
    }
    Ok((total > 0).then(|| found as f64 / total as f64))
}

/// The neighbor list of `id` on `layer` in `space`, as stored.
pub(crate) fn neighbors<L, I>(
    graph: &Graph<'_, L, I>,
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    space: &str,
    id: u128,
    layer: u8,
) -> Result<Vec<u128>>
where
    L: ReadableTable<LinkKey, &'static [u8]>,
    I: ReadableTable<(&'static str, u32), u128>,
{
    let Some(meta) = read_meta(meta, space)? else {
        return Ok(Vec::new());
    };
    let resolver = graph.resolver(space, &meta)?;
    match graph.links.get((space, id, layer)).map_err(storage)? {
        Some(guard) => match &resolver {
            Some(resolver) => crate::vnumbers::ids_of(guard.value(), resolver),
            None => Ok(bytes_links(guard.value())),
        },
        None => Ok(Vec::new()),
    }
}

impl crate::ReadTx {
    /// The neighbors of `node` on `layer` of the vector graph of `ns` (or
    /// of its vector index `index`), as stored: for tests of the graph.
    #[doc(hidden)]
    pub fn vector_neighbors(
        &self,
        ns: &str,
        index: Option<&str>,
        node: NodeId,
        layer: u8,
    ) -> Result<Vec<NodeId>> {
        let space = match index {
            Some(name) => crate::vindex::space_of(ns, name),
            None => ns.to_owned(),
        };
        Ok(neighbors(
            &self.graph(),
            &self.vector_meta,
            &space,
            node.as_u128(),
            layer,
        )?
        .into_iter()
        .map(NodeId::from_u128)
        .collect())
    }
}

#[cfg(test)]
mod quantization_tests {
    use super::*;

    #[test]
    fn quantized_dot_products_are_close() {
        let mut state = 7u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % 2_000) as f32 / 1_000.0 - 1.0
        };
        for dimension in [3, 8, 13, 128, 384] {
            let a = normalize(&(0..dimension).map(|_| next()).collect::<Vec<_>>()).unwrap();
            let b = normalize(&(0..dimension).map(|_| next()).collect::<Vec<_>>()).unwrap();
            let q = quantize(&b);
            assert_eq!(q.len(), 4 + dimension);
            let error = (dot(&a, &b) - dot_q8(&a, &q)).abs();
            // A step of 1/127 of the largest value per dimension, averaging out.
            assert!(error < 0.02, "dimension {dimension}: error {error}");
        }
        // The largest value is exact.
        let q = quantize(&[0.6, -0.8]);
        assert_eq!(q[4] as i8, 95);
        assert_eq!(q[5] as i8, -127);
    }

    #[test]
    fn every_kernel_gives_the_same_bits_on_every_processor() {
        let mut state = 11u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % 2_000_000) as f32 / 1_000_000.0 - 1.0
        };
        for dimension in [1, 7, 8, 13, 64, 383, 768, 1536] {
            let a: Vec<f32> = (0..dimension).map(|_| next()).collect();
            let b: Vec<f32> = (0..dimension).map(|_| next()).collect();
            let bytes = vector_bytes(&b);
            let q = quantize(&b);
            let pairs = [
                (dot(&a, &b), dot_body(&a, &b)),
                (squared_l2(&a, &b), squared_l2_body(&a, &b)),
                (dot_bytes(&a, &bytes), dot_body(&a, &b)),
                (dot_q8(&a, &q), dot_q8_body(&a, &q)),
            ];
            for (at, (chosen, portable)) in pairs.into_iter().enumerate() {
                assert_eq!(
                    chosen.to_bits(),
                    portable.to_bits(),
                    "kernel {at}, dimension {dimension}"
                );
            }
            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: the processor has AVX2, checked just above.
                let wide = unsafe {
                    [
                        dot_avx2(&a, &b),
                        squared_l2_avx2(&a, &b),
                        dot_bytes_avx2(&a, &bytes),
                        dot_q8_avx2(&a, &q),
                    ]
                };
                let portable = [
                    dot_body(&a, &b),
                    squared_l2_body(&a, &b),
                    dot_bytes_body(&a, &bytes),
                    dot_q8_body(&a, &q),
                ];
                for (at, (wide, portable)) in wide.into_iter().zip(portable).enumerate() {
                    assert_eq!(
                        wide.to_bits(),
                        portable.to_bits(),
                        "kernel {at}, dimension {dimension}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod level_tests {
    use super::*;
    use crate::{Grafeno, NewNode};

    fn vector(i: u128, dimension: usize) -> Vec<f32> {
        let mut state = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..dimension)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % 2_000) as f32 / 1_000.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn sequential_ids_get_the_levels_of_random_ones() {
        let hashed = Levels::default();
        let raw = Levels {
            hashed: false,
            ..hashed
        };
        let ids = || (1..=20_000u128).map(NodeId::from_u128);
        // Their low bits as they are put every one of them high above layer 0,
        // so each insert links on many layers.
        assert!(ids().all(|id| level_of(id, raw) >= 8));
        // Mixed, about 1 in m goes up a layer, as for random ids.
        let up = ids().filter(|id| level_of(*id, hashed) > 0).count();
        assert!((900..1_600).contains(&up), "{up} of 20 000 above layer 0");
        assert!(ids().all(|id| level_of(id, hashed) <= 6));
    }

    fn found_first(db: &Grafeno, ns: &str, i: u128) -> bool {
        let hits = db
            .begin_read()
            .unwrap()
            .search_vector(ns, &vector(i, 16), 1)
            .unwrap();
        hits.first().map(|hit| hit.node) == Some(NodeId::from_u128(i))
    }

    fn hashed(db: &Grafeno, ns: &str) -> bool {
        let read = db.begin_read().unwrap();
        let table = read.tx.open_table(VECTOR_META).unwrap();
        read_meta(&table, ns).unwrap().unwrap().hashed_levels
    }

    #[test]
    fn a_graph_an_earlier_release_built_keeps_its_levels_until_rebuilt() {
        let db = Grafeno::in_memory().unwrap();
        db.write(|tx| {
            // A space as an earlier release made it: levels from raw bits.
            let mut meta = VectorMeta::new(16, Params::default());
            meta.hashed_levels = false;
            tx.tx
                .open_table(VECTOR_META)
                .unwrap()
                .insert("old", encode(&meta)?.as_slice())
                .unwrap();
            for i in 1..=300u128 {
                tx.upsert_node(
                    "old",
                    NodeId::from_u128(i),
                    NewNode::new("V").embedding(vector(i, 16)),
                )?;
            }
            for i in 1..=300u128 {
                tx.upsert_node(
                    "new",
                    NodeId::from_u128(i),
                    NewNode::new("V").embedding(vector(i, 16)),
                )?;
            }
            Ok(())
        })
        .unwrap();
        assert!(!hashed(&db, "old") && hashed(&db, "new"));
        for ns in ["old", "new"] {
            assert!(db.begin_read().unwrap().check(ns).unwrap().is_ok(), "{ns}");
            assert!(
                (1..=300).step_by(37).all(|i| found_first(&db, ns, i)),
                "{ns}"
            );
        }
        // Built again, the old space takes hashed levels and stays whole.
        db.write(|tx| tx.rebuild_indexes("old").map(|_| ()))
            .unwrap();
        assert!(hashed(&db, "old"));
        assert!(db.begin_read().unwrap().check("old").unwrap().is_ok());
        assert!((1..=300).step_by(37).all(|i| found_first(&db, "old", i)));
    }
}
