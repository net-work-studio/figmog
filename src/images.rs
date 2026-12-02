//! Image bytes fetch orchestration (v0.0.2 spec §5): version-cached node
//! renders and fill images, shared by the CLI `figmog images` command
//! (`cli::images`) and `figmog serve`'s `figmog_images` tool
//! (`sessions::FileSession::images`, wired in `serve.rs`).
//!
//! Two fetch kinds behind one call: **renders** (`GET /v1/images/:key`,
//! one node → one image) and **fills** (`GET /v1/files/:key/images`, a
//! file-wide `imageRef` hash → URL map, scanned out of the *requested*
//! nodes' raw `fills` arrays). Both are cached in the `images` table,
//! keyed by [`image_key`] and version-gated exactly like `proxy_cache`
//! (`store::stale_image_ids` / `store::evict_stale_cache`) — a repeat
//! request against an unchanged file spends zero Figma API calls.
//!
//! **Opt-in render reuse (NWS-2958).** With [`RenderPolicy::reuse`] a
//! render is cached against its [`render_fingerprint`] instead — the
//! node's subtree plus the render settings — in the `render_index` /
//! `render_blobs` tables, and stays a hit across file versions until the
//! fingerprint changes. Those rows are outside the version-change
//! eviction. Each admission removes orphaned rows and enforces a byte
//! quota in the same transaction. Off by default: see `docs/SPEC.md` §15.
//!
//! **Two-step call shape.** [`scan`] (read-only, against already-open
//! table readers) then [`resolve`] (network + cache-write, against
//! `&mut KeyedStream<Id, Rec, P>`) rather than one function that does
//! both: `KeyedStream`'s pipeline type is unnameable outside its own
//! `open_store!` expansion site (see `dispatch.rs`'s and `store.rs`'s own
//! doc comments on the same constraint), so a function generic over
//! `P: Push<..>` can call `st.wtx(..)` (as `resolve` does — writes don't
//! hit this) but can't destructure `st.rtx(..)`'s reader tuple, since that
//! tuple's type is `P`'s own opaque associated type. Every caller
//! therefore calls `st.rtx(|tuple| scan(..))` at its own concrete
//! `open_store!` call site, then passes the result into `resolve` —
//! exactly the shape `store::collect_sweepable` + `store::sync` already
//! use at `cli::pull::do_pull` and `sessions::open_session_at`.
//!
//! `resolve`'s network dependencies are both injected (`api: Option<&dyn
//! FigmaApi>`, `download: &dyn Fn(&str) -> Result<Vec<u8>, ApiError>`) so
//! this module's own tests exercise the full orchestration — cache
//! hit/miss, the fills dedup, per-item 429/error handling — against a
//! scripted fake, with no live network call anywhere in this crate's test
//! suite (documented per the v0.0.2 plan: images has no automated
//! live-network test).

use std::collections::{BTreeMap, BTreeSet};

use fold::pipeline::terminal::{MultimapReader, TableReader};
use fold::pipeline::{Keyed, Push};
use fold::stream::{KeyedStream, KeyedTx, Readable};
use ring::digest::{Context, SHA256, SHA256_OUTPUT_LEN};
use serde_json::{Value, json};

use crate::api::{ApiError, FigmaApi};
use crate::assets::sha256_hex;
use crate::ident::normalize_node_ref;
use crate::model::{
    FileMeta, Id, ImageBlobRec, ImagePinRec, NodeRec, Rec, RenderBlobRec, RenderIndexRec,
};

/// [`ImageItem::kind`] for a node render.
pub const RENDER: &str = "render";
/// [`ImageItem::kind`] for a fill image.
pub const FILL: &str = "fill";

/// Current render cache generation (NWS-2960). A render row is a cache
/// hit only when its [`ImagePinRec`] marker carries this generation.
/// Generation 1 added version-pinned requests but retained stale rows when
/// live edits reused that version. Generation 2 also invalidates images
/// when a same-version pull changes metadata or records. Older rows may
/// not match the mirror and read as misses, so they get
/// refetched and overwritten when the file key and credentials are
/// available. Without either, they return an upgrade-specific error.
/// Fill rows never need a marker.
pub const RENDER_PIN_GENERATION: u32 = 2;

/// Version of the render fingerprint scheme (NWS-2958), folded into every
/// fingerprint and stored on every [`RenderIndexRec`]. Bump it whenever
/// what [`render_fingerprint`] hashes changes: every row stored under an
/// older scheme then reads as an orphan and is evicted, never served.
pub const RENDER_FINGERPRINT_SCHEME: u32 = 2;

/// Default hard byte quota for fingerprint-indexed render bytes
/// (`render_blobs`, NWS-2958): 256 MiB. Counts each distinct blob once.
pub const RENDER_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// How one image request treats cached renders (NWS-2958). The default
/// is exactly the pre-NWS-2958 behavior: renders are cached per file
/// version only, and nothing is written to or read from the
/// fingerprint-indexed render cache. Explicit refresh additionally
/// invalidates any fingerprinted copies of the refreshed identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderPolicy {
    /// Opt in to cross-version render reuse: a render stays a hit for as
    /// long as its node's [`render_fingerprint`] is unchanged, whatever
    /// else in the file was edited. Off by default until the rendering
    /// contract is confirmed against Figma's images endpoint.
    pub reuse: bool,
    /// Ignore every cached render (version-pinned and fingerprinted) and
    /// refetch, replacing or invalidating both cache representations
    /// after success. Fills are content-addressed and unaffected.
    pub refresh: bool,
    /// Hard byte quota for fingerprint-indexed render bytes, enforced
    /// in the transaction that admits each fingerprinted render.
    pub max_bytes: u64,
}

impl Default for RenderPolicy {
    fn default() -> Self {
        RenderPolicy {
            reuse: false,
            refresh: false,
            max_bytes: RENDER_CACHE_MAX_BYTES,
        }
    }
}

/// The read handles [`scan`]/[`scan_split`] need, borrowed from one
/// `st.rtx(..)` reader tuple at a concrete `open_store!` site (see this
/// module's doc comment for why the tuple itself can't be passed).
pub struct ScanReaders<'r, 'a, R: Readable> {
    pub nodes: &'r TableReader<'a, R, String, NodeRec>,
    pub children: &'r MultimapReader<'a, R, String, (u32, String)>,
    pub meta: &'r TableReader<'a, R, u8, FileMeta>,
    pub images: &'r TableReader<'a, R, String, ImageBlobRec>,
    pub pins: &'r TableReader<'a, R, String, ImagePinRec>,
    pub render_index: &'r TableReader<'a, R, String, RenderIndexRec>,
    pub render_blobs: &'r TableReader<'a, R, String, RenderBlobRec>,
}

/// Bind a [`ScanReaders`] named `$r` from one `st.rtx(..)` reader tuple
/// (`figmog_pipeline!`'s top-level order — see `dispatch::RootReaders`)
/// and evaluate `$body` with it: the one place that knows which tuple
/// positions [`scan`] reads.
#[macro_export]
macro_rules! with_scan_readers {
    ($tuple:expr, |$r:ident| $body:expr) => {{
        let (
            (nodes, children, ..),
            _,
            _,
            _,
            _,
            _,
            meta,
            _,
            _,
            images,
            pins,
            _,
            render_index,
            render_blobs,
        ) = $tuple;
        let $r = $crate::images::ScanReaders {
            nodes: &nodes,
            children: &children,
            meta: &meta,
            images: &images,
            pins: &pins,
            render_index: &render_index,
            render_blobs: &render_blobs,
        };
        $body
    }};
}

/// Fingerprint of what a render of `node_id` at `format`/`scale_milli`
/// shows (NWS-2958), as SHA-256 hex — or `None` when figmog can't vouch
/// for one, and the render falls back to plain per-version caching.
///
/// A fixed-size digest of the following is hashed together with
/// [`RENDER_FINGERPRINT_SCHEME`], `format` and `scale_milli`:
///
/// - **the subtree**: every node's stored canonical raw JSON
///   ([`NodeRec::raw`]), hashed in preorder and child order as nested
///   `[raw, [children...]]` arrays. Instance children arrive expanded in
///   the REST response, variable and style values are baked into the raw
///   properties, image fills are referenced by content hash and fonts are
///   named in text styles, so this is nearly everything that affects the
///   picture. Node ids are part of the raw JSON, so a fingerprint belongs
///   to exactly one node;
/// - **local main components** (conservative): for every INSTANCE in the
///   subtree whose main component is mirrored, that component's own
///   subtree hash, transitively — so editing a main component invalidates
///   its instances' renders even if an expansion missed the change;
/// - **inherited variable modes** (conservative): every ancestor's
///   `explicitVariableModes`, root first.
///
/// `None` (the conservative fallback) when the node, an ancestor or a
/// subtree node is missing from the mirror, when an earlier sibling is a
/// mask (`isMask`) that might clip it, or when the tree is inconsistent.
pub fn render_fingerprint<R: Readable>(
    nodes: &TableReader<'_, R, String, NodeRec>,
    children: &MultimapReader<'_, R, String, (u32, String)>,
    node_id: &str,
    format: &str,
    scale_milli: u32,
) -> Option<String> {
    Fingerprinter::new(nodes, children).fingerprint(node_id, format, scale_milli)
}

type FingerprintDigest = [u8; SHA256_OUTPUT_LEN];
type ComponentFingerprint = (Option<FingerprintDigest>, BTreeSet<String>);

fn finish_sha256(context: Context) -> FingerprintDigest {
    context
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digest length")
}

/// [`render_fingerprint`] with the per-node digest memoized across format
/// and scale. Nested subjects each retain just one digest.
struct Fingerprinter<'r, 'a, R: Readable> {
    nodes: &'r TableReader<'a, R, String, NodeRec>,
    children: &'r MultimapReader<'a, R, String, (u32, String)>,
    base: BTreeMap<String, Option<FingerprintDigest>>,
    components: BTreeMap<String, Option<ComponentFingerprint>>,
    /// Earliest mask/unreadable sibling per parent, computed once per
    /// sibling list rather than parsing every prefix for every subject.
    sibling_limits: BTreeMap<String, SiblingMasks>,
}

struct SiblingMasks {
    edges: Vec<(u32, String)>,
    cursor: usize,
    mask: Option<u32>,
    unreadable: Option<u32>,
}

impl<'r, 'a, R: Readable> Fingerprinter<'r, 'a, R> {
    fn new(
        nodes: &'r TableReader<'a, R, String, NodeRec>,
        children: &'r MultimapReader<'a, R, String, (u32, String)>,
    ) -> Self {
        Fingerprinter {
            nodes,
            children,
            base: BTreeMap::new(),
            components: BTreeMap::new(),
            sibling_limits: BTreeMap::new(),
        }
    }

    fn fingerprint(&mut self, node_id: &str, format: &str, scale_milli: u32) -> Option<String> {
        if !self.base.contains_key(node_id) {
            let base = self.compute_base(node_id);
            self.base.insert(node_id.to_string(), base);
        }
        let base = self.base.get(node_id)?.as_ref()?;
        let mut input = format!(
            "figmog-render-fingerprint\0{RENDER_FINGERPRINT_SCHEME}\0{format}\0{scale_milli}\0"
        )
        .into_bytes();
        input.extend_from_slice(base);
        Some(sha256_hex(&input))
    }

    fn compute_base(&mut self, node_id: &str) -> Option<FingerprintDigest> {
        let node = self.nodes.get(&node_id.to_string())?;
        if self.masked_by_sibling(&node)? {
            return None;
        }
        let context = self.inherited_modes(&node)?;
        let (subtree, mut pending) = subtree_digest(self.nodes, self.children, node_id)?;

        // Transitive local main components, each hashed once.
        let mut deps = BTreeMap::new();
        while let Some(component_id) = pending.pop_first() {
            if deps.contains_key(&component_id) {
                continue;
            }
            if !self.components.contains_key(&component_id) {
                let computed = if self.nodes.contains(&component_id) {
                    subtree_digest(self.nodes, self.children, &component_id)
                        .map(|(digest, more)| (Some(digest), more))
                } else {
                    // A remote (library) main component: only the REST
                    // expansion inside the instance can speak for it.
                    Some((None, BTreeSet::new()))
                };
                self.components.insert(component_id.clone(), computed);
            }
            let (hash, more) = self.components.get(&component_id)?.as_ref()?;
            deps.insert(component_id, *hash);
            pending.extend(more.iter().filter(|c| !deps.contains_key(*c)).cloned());
        }
        let mut base = Context::new(&SHA256);
        base.update(context.as_bytes());
        base.update(b"\0");
        base.update(&serde_json::to_vec(&deps).ok()?);
        base.update(b"\0");
        base.update(&subtree);
        Some(finish_sha256(base))
    }

    /// Every ancestor's `explicitVariableModes`, root first, as canonical
    /// JSON; `None` if an ancestor is missing or unreadable.
    fn inherited_modes(&self, node: &NodeRec) -> Option<String> {
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        let mut parent = node.parent_id.clone();
        while let Some(parent_id) = parent {
            if !seen.insert(parent_id.clone()) {
                return None;
            }
            let ancestor = self.nodes.get(&parent_id)?;
            let raw: Value = serde_json::from_str(&ancestor.raw).ok()?;
            if let Some(modes) = raw.get("explicitVariableModes") {
                chain.push(json!([parent_id, modes]));
            }
            parent = ancestor.parent_id;
        }
        chain.reverse();
        serde_json::to_string(&chain).ok()
    }

    /// Whether a sibling drawn before `node` is a mask. Such a mask clips
    /// `node` in the canvas, and figmog doesn't know whether a
    /// single-node export applies it, so the render isn't fingerprinted.
    fn masked_by_sibling(&mut self, node: &NodeRec) -> Option<bool> {
        let Some(parent_id) = &node.parent_id else {
            return Some(false);
        };
        if !self.sibling_limits.contains_key(parent_id) {
            let mut edges = self.children.get(parent_id);
            edges.sort();
            self.sibling_limits.insert(
                parent_id.clone(),
                SiblingMasks {
                    edges,
                    cursor: 0,
                    mask: None,
                    unreadable: None,
                },
            );
        }
        let siblings = self.sibling_limits.get_mut(parent_id)?;
        while let Some((index, sibling_id)) = siblings.edges.get(siblings.cursor) {
            if *index >= node.child_index {
                break;
            }
            siblings.cursor += 1;
            let raw = self
                .nodes
                .get(sibling_id)
                .and_then(|sibling| serde_json::from_str::<Value>(&sibling.raw).ok());
            match raw {
                None => {
                    siblings.unreadable.get_or_insert(*index);
                }
                Some(raw) if raw.get("isMask").and_then(Value::as_bool) == Some(true) => {
                    siblings.mask.get_or_insert(*index);
                }
                Some(_) => {}
            }
        }
        if siblings
            .unreadable
            .is_some_and(|index| index < node.child_index)
        {
            return None;
        }
        Some(siblings.mask.is_some_and(|index| index < node.child_index))
    }
}

/// Hash `root`'s subtree as nested `[raw, [children...]]` JSON arrays in
/// child order and collect its instance component ids. Stream directly
/// into the digest with an iterative walk. Return `None` if a node is
/// missing or the children edges revisit a node.
fn subtree_digest<R: Readable>(
    nodes: &TableReader<'_, R, String, NodeRec>,
    children: &MultimapReader<'_, R, String, (u32, String)>,
    root: &str,
) -> Option<(FingerprintDigest, BTreeSet<String>)> {
    enum Step {
        Open(String),
        Close,
    }
    let mut hash = Context::new(&SHA256);
    let mut separator: &[u8] = b"";
    let mut components = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut stack = vec![Step::Open(root.to_string())];
    while let Some(step) = stack.pop() {
        match step {
            Step::Close => {
                hash.update(b"]]");
                separator = b",";
            }
            Step::Open(id) => {
                if !seen.insert(id.clone()) {
                    return None;
                }
                let node = nodes.get(&id)?;
                hash.update(separator);
                hash.update(b"[");
                hash.update(node.raw.as_bytes());
                hash.update(b",[");
                separator = b"";
                if let Some(component_id) = node.component_id {
                    components.insert(component_id);
                }
                let mut edges = children.get(&id);
                edges.sort();
                stack.push(Step::Close);
                for (_, child) in edges.into_iter().rev() {
                    stack.push(Step::Open(child));
                }
            }
        }
    }
    Some((finish_sha256(hash), components))
}

/// The digest a fingerprinted render's bytes are stored and validated
/// under ([`RenderBlobRec::sha256`]): SHA-256, lowercase hex.
pub fn render_blob_digest(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

/// Whether a stored render blob is intact for `row`: its bytes hash to
/// the key both rows name, at the recorded length.
fn blob_is_valid(blob: &RenderBlobRec, row: &RenderIndexRec) -> bool {
    blob.sha256 == row.sha256
        && blob.bytes.len() as u64 == row.byte_len
        && sha256_hex(&blob.bytes) == row.sha256
}

/// What [`plan_render_eviction`] removes: index rows (fingerprints) in
/// eviction order, and the blobs (SHA-256 keys) no remaining row
/// references, sorted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RenderEviction {
    pub index: Vec<String>,
    pub blobs: Vec<String>,
}

/// Plan the fingerprint-indexed render cache's eviction (NWS-2958), in
/// two separate passes over `index` ordered oldest first (`seq`, then
/// fingerprint as the deterministic tie-break):
///
/// 1. **orphan cleanup**: every row in `orphans` — renders whose
///    fingerprint no node has any more;
/// 2. **hard byte quota**: while the distinct blobs the remaining rows
///    reference exceed `max_bytes`, the oldest remaining row, valid or
///    not.
///
/// A blob is removed once no remaining row references it.
pub fn plan_render_eviction(
    index: &BTreeMap<String, RenderIndexRec>,
    orphans: &BTreeSet<String>,
    max_bytes: u64,
) -> RenderEviction {
    let mut plan = RenderEviction::default();
    RenderCache::new(index.clone()).prune(orphans, max_bytes, &mut plan);
    plan.blobs.sort_unstable();
    plan
}

/// In-memory index metadata for this writer. Track the oldest entries and
/// distinct bytes incrementally so enforcing the quota after each render
/// does not rescan the cache for each download.
#[derive(Default)]
struct RenderCache {
    index: BTreeMap<String, RenderIndexRec>,
    by_age: BTreeSet<(u64, String)>,
    /// Blob digest -> (byte length, referencing rows).
    blob_refs: BTreeMap<String, (u64, usize)>,
    bytes: u128,
}

impl RenderCache {
    fn new(index: BTreeMap<String, RenderIndexRec>) -> Self {
        let mut cache = Self::default();
        for (fp, row) in index {
            cache.insert(fp, row);
        }
        cache
    }

    fn insert(&mut self, fp: String, row: RenderIndexRec) {
        let refs = self
            .blob_refs
            .entry(row.sha256.clone())
            .or_insert((row.byte_len, 0));
        if refs.1 == 0 {
            self.bytes += u128::from(refs.0);
        }
        refs.1 += 1;
        self.by_age.insert((row.seq, fp.clone()));
        self.index.insert(fp, row);
    }

    fn remove(&mut self, fp: &str, blobs: &mut Vec<String>) -> bool {
        let Some((fp, row)) = self.index.remove_entry(fp) else {
            return false;
        };
        self.by_age.remove(&(row.seq, fp));
        let refs = self.blob_refs.get_mut(&row.sha256).expect("indexed blob");
        refs.1 -= 1;
        if refs.1 == 0 {
            self.bytes -= u128::from(refs.0);
            self.blob_refs.remove(&row.sha256);
            blobs.push(row.sha256);
        }
        true
    }

    fn evict(&mut self, fp: String, plan: &mut RenderEviction) {
        if self.remove(&fp, &mut plan.blobs) {
            plan.index.push(fp);
        }
    }

    fn replace(
        &mut self,
        orphans: &mut BTreeSet<String>,
        invalidated: Vec<String>,
        replacement: Option<&RenderIndexRec>,
    ) -> RenderEviction {
        let mut plan = RenderEviction::default();
        if let Some(row) = replacement {
            orphans.remove(&row.fingerprint);
            self.remove(&row.fingerprint, &mut plan.blobs);
            self.insert(row.fingerprint.clone(), row.clone());
            plan.blobs.retain(|sha| sha != &row.sha256);
        }
        for fp in invalidated {
            if replacement.is_some_and(|row| row.fingerprint == fp) {
                continue;
            }
            orphans.remove(&fp);
            self.evict(fp, &mut plan);
        }
        plan
    }

    fn prune(&mut self, orphans: &BTreeSet<String>, max_bytes: u64, plan: &mut RenderEviction) {
        if !orphans.is_empty() {
            let orphans: Vec<_> = self
                .by_age
                .iter()
                .filter(|(_, fp)| orphans.contains(fp))
                .map(|(_, fp)| fp.clone())
                .collect();
            for fp in orphans {
                self.evict(fp, plan);
            }
        }
        while self.bytes > u128::from(max_bytes) {
            let (_, fp) = self
                .by_age
                .first()
                .expect("bytes belong to an indexed render");
            self.evict(fp.clone(), plan);
        }
    }
}

/// A caller with no Figma API token still gets every cache hit for free
/// (spec §5: "a repeat request on an unchanged file spends zero budget");
/// ordinary misses get this per-item manifest error instead of a wasted
/// (guaranteed-401) network attempt. Unverified renders prepend their
/// upgrade-specific explanation.
const NO_TOKEN_MSG: &str = "FIGMA_TOKEN is unset or empty and no saved token is available — required for image downloads; an empty FIGMA_TOKEN disables saved credentials, so unset it to use saved credentials; run `figmog auth login` or set FIGMA_TOKEN";

/// Distinguish an upgrade's unverified bytes from a genuinely absent row.
const UNVERIFIED_RENDER_MSG: &str = "cached render bytes lack a valid version pin (for example, cached before this upgrade), so their mirrored version cannot be verified; the existing bytes remain on disk";

/// An explicit store can serve cached bytes, but its records do not
/// establish the file key needed to fetch a miss safely.
const NO_FILE_KEY_MSG: &str = "image is not cached for this request and file version; --db selects a store without a file key, so it cannot fetch missing images. Run `figmog pull <file-key-or-url>`, then `figmog images <node-id>...` without --db";

/// Content blocks over roughly this many bytes are excluded from the MCP
/// tool's inline content (spec §5's "1MB" cap) — 1 MiB exactly, matching
/// the spec's own "1MB each" wording as closely as a byte count can.
///
/// **Measured on the encoded payload actually shipped, not raw image
/// bytes.** A raster image ships as base64, which inflates the raw byte
/// count by roughly 4/3 (RFC 4648) — a ~786KB PNG becomes a ~1.05MB
/// `data` string, already over this cap even though the *file* is well
/// under 1MB. `to_mcp_content` therefore encodes once, measures the
/// encoded string's length, and compares that (see its own doc comment).
/// SVG ships as raw text (no base64 step — see that function's SVG
/// branch), so for SVG this cap is measured on the markup's own UTF-8
/// byte length directly, which happens to equal the raw byte count.
pub const CONTENT_SIZE_CAP: usize = 1_048_576;

/// Which image sources a request needs from each node.
#[derive(Clone, Copy)]
pub(crate) enum Selection {
    Both,
    Renders,
    Fills,
}

/// Deterministic hex key for one cached image row: FNV-1a 64 (same
/// constants and separator discipline as `cache::cache_key`'s own doc
/// comment, extended from two fields to four) over `kind`+NUL+`subject`+
/// NUL+`format`+NUL+`scale_milli` (decimal) — a boundary shift across any
/// adjacent pair can't collide two distinct cache rows.
///
/// Fills are never format-parameterized (Figma's fills endpoint takes no
/// `format` query — a given `imageRef` always resolves to the same
/// bytes), so every fill lookup/store call passes `format = ""` here
/// regardless of the format actually discovered on download; only render
/// keys vary by the caller's requested format.
pub fn image_key(kind: &str, subject: &str, format: &str, scale_milli: u32) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let scale_str = scale_milli.to_string();
    let mut hash = OFFSET_BASIS;
    for byte in kind
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(subject.as_bytes())
        .chain(std::iter::once(&0u8))
        .chain(format.as_bytes())
        .chain(std::iter::once(&0u8))
        .chain(scale_str.as_bytes())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

/// `scale` (a caller-facing `f64`, e.g. `1.5`) as the integer milli-scale
/// [`ImageBlobRec::scale_milli`]/[`image_key`] store — `None` (Figma's own
/// default) is `1000` (1×).
pub fn scale_milli(scale: Option<f64>) -> u32 {
    match scale {
        Some(s) => (s * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32,
        None => 1000,
    }
}

/// Normalize and dedup a caller's raw id list — accepts anything
/// `ident::normalize_node_ref` does (bare ids, `0-1` dash form, Figma URLs
/// carrying `node-id=`, spec §2b) — preserving first-seen order. Callers
/// run this once and pass the same `Vec` to both [`scan`] and [`resolve`].
pub fn normalize_ids(ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in ids {
        let id = normalize_node_ref(raw);
        if seen.insert(id.clone()) {
            out.push(id);
        }
    }
    out
}

/// One fetched (or cache-hit) image: a node render or a fill image, ready
/// for a caller to write to disk and/or wrap as MCP content.
#[derive(Debug, Clone)]
pub struct ImageItem {
    /// Node id (`kind == RENDER`) or `imageRef` hash (`kind == FILL`).
    pub subject: String,
    pub kind: &'static str,
    pub format: String,
    /// Empty when `error.is_some()`.
    pub bytes: Vec<u8>,
    pub cached: bool,
    pub error: Option<String>,
}

impl ImageItem {
    /// This item's manifest row: `{"id"|"ref": subject, "kind", "format",
    /// "bytes": <byte count>, "cached", "error"?}` — `id` for a render,
    /// `ref` for a fill (spec §5: `[{id|ref, kind, path, bytes, cached}]`).
    /// Never carries raw bytes or a `path` — callers (`cli::images`,
    /// `serve.rs`'s tool wrapping) layer those in themselves, since only
    /// the CLI knows about `--out` files at all.
    pub fn manifest_entry(&self) -> Value {
        let mut obj = serde_json::Map::new();
        let subject_key = if self.kind == RENDER { "id" } else { "ref" };
        obj.insert(subject_key.to_string(), json!(self.subject));
        obj.insert("kind".to_string(), json!(self.kind));
        obj.insert("format".to_string(), json!(self.format));
        obj.insert("bytes".to_string(), json!(self.bytes.len()));
        obj.insert("cached".to_string(), json!(self.cached));
        if let Some(e) = &self.error {
            obj.insert("error".to_string(), json!(e));
        }
        Value::Object(obj)
    }
}

/// Everything the read-only half of image fetching can determine from the
/// mirror alone, with no network access: the current file version, every
/// render/fill cache hit, and the set of `imageRef`s the requested nodes'
/// raw `fills` reference — plus, when render reuse is opted in
/// (NWS-2958), each requested render's fingerprint. A possible cache
/// write also collects the render index with its orphans for upkeep.
/// Produced by [`scan`], consumed by [`resolve`] —
/// see this module's doc comment for why they're split at all.
pub struct Scanned {
    misses: CacheMisses,
    render_hits: BTreeMap<String, ImageItem>,
    fill_hits: BTreeMap<String, ImageItem>,
}

pub(crate) struct CacheMisses {
    version: String,
    renders: Vec<String>,
    unverified_renders: BTreeSet<String>,
    fills: Vec<String>,
    policy: RenderPolicy,
    /// Requested render id -> fingerprint (opted-in requests only; ids
    /// without one fall back to per-version caching).
    render_fps: BTreeMap<String, String>,
    /// Every stored render index row, collected only for a possible
    /// write/refresh. Cache-only requests need only keyed lookups.
    render_index: BTreeMap<String, RenderIndexRec>,
    /// Fingerprints in `render_index` no node has any more.
    orphans: BTreeSet<String>,
    #[cfg(test)]
    fingerprint_work: (usize, usize),
    #[cfg(test)]
    fingerprint_memo_bytes: usize,
}

/// Whether a row fetched by its key hash actually belongs to the
/// requested `(kind, subject)` pair (and, for a render, the requested
/// `format`/`scale_milli` too) — the same "never trust the key hash
/// alone" discipline `cache::lookup` documents (I-3 there): a
/// non-cryptographic FNV-64 hash is trivially collidable, and a colliding
/// row must read as a miss, not get served as a different item's bytes.
/// Fills skip the format/scale check on purpose: [`image_key`] always
/// keys a fill's row with `format = ""`/`scale_milli = 1000` regardless
/// of the format actually discovered on download (see that function's
/// own doc comment), so checking the *stored* `format` there would reject
/// every legitimate fill hit, not just collisions.
fn matches_identity(
    rec: &ImageBlobRec,
    kind: &str,
    subject: &str,
    format: &str,
    scale_milli: u32,
) -> bool {
    if rec.kind != kind || rec.subject != subject {
        return false;
    }
    kind != RENDER || (rec.format == format && rec.scale_milli == scale_milli)
}

/// Read-only half of image fetching: cache lookups plus fill-ref
/// detection, against already-open table readers — call inside
/// `st.rtx(|tuple| images::scan(..))` at a concrete `open_store!` site.
/// `node_ids` must already be normalized/deduped ([`normalize_ids`]).
///
/// The mirrored version read here is captured in [`Scanned`] and is the
/// only version [`resolve`] uses — both as the render request's
/// `version` parameter and as the stored rows' `file_version` — so a
/// pull landing between the two halves can't relabel a fetch.
pub fn scan<R: Readable>(
    readers: &ScanReaders<'_, '_, R>,
    node_ids: &[String],
    format: &str,
    scale_milli: u32,
    policy: RenderPolicy,
) -> Scanned {
    scan_split(readers, node_ids, node_ids, format, scale_milli, policy)
}

/// [`scan`] with the renders and the fill scan asked for separately
/// (NWS-2952): `render_ids` are rendered, `fill_ids`' own `fills` are
/// scanned for imageRefs. `figmog assets export` renders its icons
/// without fetching their fills, and fetches image fills without
/// rendering the nodes that hold them; pass the same `render_ids` to
/// [`resolve`].
///
/// With `policy.reuse` (NWS-2958) a render is first looked up by its
/// [`render_fingerprint`] in the render index, whose blob must still hash
/// to its recorded digest; a miss there, or a node without a fingerprint,
/// falls back to the per-version lookup. `policy.refresh` skips every
/// render lookup.
pub fn scan_split<R: Readable>(
    readers: &ScanReaders<'_, '_, R>,
    render_ids: &[String],
    fill_ids: &[String],
    format: &str,
    scale_milli: u32,
    policy: RenderPolicy,
) -> Scanned {
    let mut render_hits = BTreeMap::new();
    let mut fill_hits = BTreeMap::new();
    let misses = scan_with(
        readers,
        render_ids,
        fill_ids,
        format,
        scale_milli,
        policy,
        &mut |item| {
            let hits = if item.kind == RENDER {
                &mut render_hits
            } else {
                &mut fill_hits
            };
            hits.insert(item.subject.clone(), item);
            Ok(())
        },
    )
    .expect("collecting cache hits cannot fail");
    Scanned {
        misses,
        render_hits,
        fill_hits,
    }
}

/// Visit hits one at a time, retaining only the metadata needed to fetch
/// misses. The owner uses this path to stream a batch without holding its bytes.
pub(crate) fn scan_with<R: Readable>(
    readers: &ScanReaders<'_, '_, R>,
    render_ids: &[String],
    fill_ids: &[String],
    format: &str,
    scale_milli: u32,
    policy: RenderPolicy,
    emit: &mut dyn FnMut(ImageItem) -> Result<(), String>,
) -> Result<CacheMisses, String> {
    let ScanReaders {
        nodes,
        children,
        meta,
        images,
        pins,
        render_index,
        render_blobs,
    } = readers;
    let version = meta.get(&0).map(|m| m.version.clone()).unwrap_or_default();

    let mut fingerprinter = Fingerprinter::new(nodes, children);
    // Without version provenance a fingerprint cannot vouch for pinned
    // bytes. Preserve existing rows, but neither read nor maintain them.
    let reuse = policy.reuse && !version.is_empty();
    let mut render_fps: BTreeMap<String, String> = BTreeMap::new();
    let mut renders = Vec::new();
    let mut unverified_renders = BTreeSet::new();
    for id in render_ids {
        let fingerprint = if reuse {
            fingerprinter.fingerprint(id, format, scale_milli)
        } else {
            None
        };
        if let Some(fp) = &fingerprint {
            render_fps.insert(id.clone(), fp.clone());
        }
        if policy.refresh {
            renders.push(id.clone());
            continue;
        }
        let fingerprinted = fingerprint
            .and_then(|fp| render_index.get(&fp))
            .filter(|row| {
                row.scheme == RENDER_FINGERPRINT_SCHEME
                    && row.subject == *id
                    && row.format == format
                    && row.scale_milli == scale_milli
            })
            .and_then(|row| {
                render_blobs
                    .get(&row.sha256)
                    .filter(|blob| blob_is_valid(blob, &row))
            });
        let bytes = match fingerprinted {
            Some(blob) => Some(blob.bytes),
            None => {
                let key = image_key(RENDER, id, format, scale_milli);
                match images.get(&key).filter(|rec| {
                    rec.file_version == version
                        && matches_identity(rec, RENDER, id, format, scale_milli)
                }) {
                    Some(rec)
                        if pins.get(&key).is_some_and(|pin| {
                            pin.generation == RENDER_PIN_GENERATION
                                && pin.file_version == rec.file_version
                        }) =>
                    {
                        Some(rec.bytes)
                    }
                    Some(_) => {
                        unverified_renders.insert(id.clone());
                        None
                    }
                    None => None,
                }
            }
        };
        if let Some(bytes) = bytes {
            emit(ImageItem {
                subject: id.clone(),
                kind: RENDER,
                format: format.to_string(),
                bytes,
                cached: true,
                error: None,
            })?;
        } else {
            renders.push(id.clone());
        }
    }

    // Cache maintenance is only needed on a possible write. In
    // particular, a single hit (or a fills-only request) never collects
    // or re-fingerprints unrelated render rows.
    let may_write = !renders.is_empty();
    let index: BTreeMap<String, RenderIndexRec> =
        if may_write && (reuse || policy.refresh) && !version.is_empty() {
            render_index.iter().collect()
        } else {
            BTreeMap::new()
        };
    // Orphans are checked only during write maintenance. Even rows
    // fetched at the current Figma version need checking here: another
    // pull can widen that version's mirror with vector geometry.
    let orphans: BTreeSet<String> = index
        .iter()
        .filter(|(fp, row)| {
            reuse
                && (row.scheme != RENDER_FINGERPRINT_SCHEME
                    || fingerprinter
                        .fingerprint(&row.subject, &row.format, row.scale_milli)
                        .as_ref()
                        != Some(*fp))
        })
        .map(|(fp, _)| fp.clone())
        .collect();

    let mut fill_refs: BTreeSet<String> = BTreeSet::new();
    for id in fill_ids {
        if let Some(n) = nodes.get(id)
            && let Ok(raw) = crate::deep_json::from_str(&n.raw)
        {
            fill_refs.extend(extract_image_refs(&raw));
        }
    }

    let mut fills = Vec::new();
    for r in fill_refs {
        let key = image_key(FILL, &r, "", 1000);
        if let Some(rec) = images.get(&key)
            && rec.file_version == version
            && matches_identity(&rec, FILL, &r, "", 1000)
        {
            emit(ImageItem {
                subject: r,
                kind: FILL,
                format: rec.format.clone(),
                bytes: rec.bytes,
                cached: true,
                error: None,
            })?;
        } else {
            fills.push(r);
        }
    }

    Ok(CacheMisses {
        version,
        renders,
        unverified_renders,
        fills,
        policy,
        render_fps,
        render_index: index,
        orphans,
        #[cfg(test)]
        fingerprint_work: (
            fingerprinter.base.len(),
            fingerprinter
                .sibling_limits
                .values()
                .map(|siblings| siblings.cursor)
                .sum(),
        ),
        #[cfg(test)]
        fingerprint_memo_bytes: fingerprinter
            .base
            .values()
            .flatten()
            .map(|base| base.len())
            .sum(),
    })
}

/// Network + cache-write half of image fetching: fetch every render/fill
/// miss `scan` didn't already resolve — at most one `images_render` call
/// covering every render miss, at most one `file_image_fills` call
/// covering every distinct `imageRef` miss (spec §5) — cache the results,
/// and return every item in `node_ids`' request order followed by the
/// scanned fill refs' sorted order. `api: None` means "no Figma API token
/// available": cache hits still resolve fully; every miss gets a
/// missing-credential error instead of a network attempt. `file_key: None`
/// allows cache extraction from an explicit store without a known file
/// identity; misses report that missing identity, even if a token exists.
///
/// With render reuse opted in, a fetched render with a fingerprint is
/// committed alongside the render cache's eviction plan. A refresh
/// also replaces the per-version row in the same transaction.
#[allow(clippy::too_many_arguments)]
pub fn resolve<P: Push<Keyed<Id, Rec>>>(
    st: &mut KeyedStream<Id, Rec, P>,
    scanned: Scanned,
    api: Option<&dyn FigmaApi>,
    download: &dyn Fn(&str) -> Result<Vec<u8>, ApiError>,
    file_key: Option<&str>,
    node_ids: &[String],
    format: &str,
    scale: Option<f64>,
) -> Vec<ImageItem> {
    let Scanned {
        misses,
        mut render_hits,
        mut fill_hits,
    } = scanned;
    resolve_with(
        st,
        misses,
        api,
        download,
        file_key,
        format,
        scale,
        &mut |item| {
            let hits = if item.kind == RENDER {
                &mut render_hits
            } else {
                &mut fill_hits
            };
            hits.insert(item.subject.clone(), item);
            Ok(())
        },
    )
    .expect("collecting resolved images cannot fail");
    node_ids
        .iter()
        .filter_map(|id| render_hits.remove(id))
        .chain(fill_hits.into_values())
        .collect()
}

/// Fetch and cache the outstanding assets using one Figma request per kind,
/// delivering each item's result before fetching the next one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_with<P: Push<Keyed<Id, Rec>>>(
    st: &mut KeyedStream<Id, Rec, P>,
    misses: CacheMisses,
    api: Option<&dyn FigmaApi>,
    download: &dyn Fn(&str) -> Result<Vec<u8>, ApiError>,
    file_key: Option<&str>,
    format: &str,
    scale: Option<f64>,
    emit: &mut dyn FnMut(ImageItem) -> Result<(), String>,
) -> Result<(), String> {
    let CacheMisses {
        version,
        renders: render_misses,
        unverified_renders,
        fills: fill_misses,
        policy,
        render_fps,
        render_index,
        mut orphans,
        ..
    } = misses;
    // Fingerprinted renders written by this call (NWS-2958) get insertion
    // sequence numbers after every stored row's.
    let mut next_seq = render_index.values().map(|row| row.seq).max().unwrap_or(0) + 1;
    let scale_m = scale_milli(scale);
    let mut refresh_fps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if policy.refresh {
        for (fp, row) in &render_index {
            if row.format == format && row.scale_milli == scale_m {
                refresh_fps
                    .entry(row.subject.clone())
                    .or_default()
                    .push(fp.clone());
            }
        }
    }
    let mut render_cache = RenderCache::new(render_index);
    let unavailable_reason = if file_key.is_none() {
        NO_FILE_KEY_MSG
    } else {
        NO_TOKEN_MSG
    };
    let api = api.zip(file_key);
    // NWS-2960: pin every render request to the version captured by
    // `scan` — the same value stored as each fetched row's `file_version`.
    let pinned_version = (!version.is_empty()).then_some(version.as_str());

    if !render_misses.is_empty() {
        match api {
            None => {
                for id in &render_misses {
                    let message = if unverified_renders.contains(id) {
                        if file_key.is_none() {
                            format!(
                                "{UNVERIFIED_RENDER_MSG}; --db cannot refresh them without a file key. Run `figmog pull <file-key-or-url>`, then `figmog images <node-id>...` without --db to fetch a verified render"
                            )
                        } else {
                            format!(
                                "{UNVERIFIED_RENDER_MSG}; {NO_TOKEN_MSG}. After restoring credentials, restart any running `figmog serve` (if using `FIGMA_TOKEN`, start the server with the updated environment), then retry `figmog images <node-id>...` to fetch a verified render"
                            )
                        }
                    } else {
                        unavailable_reason.to_string()
                    };
                    emit(error_item(RENDER, id, format.to_string(), message))?;
                }
            }
            Some((api, key)) => {
                match api.images_render(key, &render_misses, format, scale, pinned_version) {
                    Ok(resp) => {
                        let url_map = resp.get("images").and_then(Value::as_object);
                        for id in &render_misses {
                            let url = url_map.and_then(|m| m.get(id)).and_then(Value::as_str);
                            let item = match url {
                                None => error_item(
                                    RENDER,
                                    id,
                                    format.to_string(),
                                    "no render available for this node".to_string(),
                                ),
                                Some(url) => match download(url) {
                                    Ok(bytes) => {
                                        let replacement = render_fps.get(id).map(|fp| {
                                            let row = RenderIndexRec {
                                                fingerprint: fp.clone(),
                                                scheme: RENDER_FINGERPRINT_SCHEME,
                                                subject: id.clone(),
                                                format: format.to_string(),
                                                scale_milli: scale_m,
                                                file_version: version.clone(),
                                                seq: next_seq,
                                                sha256: sha256_hex(&bytes),
                                                byte_len: bytes.len() as u64,
                                            };
                                            next_seq += 1;
                                            row
                                        });
                                        let mut evict = render_cache.replace(
                                            &mut orphans,
                                            refresh_fps.remove(id).unwrap_or_default(),
                                            replacement.as_ref(),
                                        );
                                        if replacement.is_some() {
                                            render_cache.prune(
                                                &std::mem::take(&mut orphans),
                                                policy.max_bytes,
                                                &mut evict,
                                            );
                                        }
                                        // Commit the refresh and quota evictions together,
                                        // before starting the next download.
                                        st.wtx(|tx| {
                                            if let Some(row) = &replacement
                                                && render_cache.index.contains_key(&row.fingerprint)
                                            {
                                                upsert_render(tx, row, &bytes);
                                            }
                                            if replacement.is_none() || policy.refresh {
                                                let key = image_key(RENDER, id, format, scale_m);
                                                upsert_image(
                                                    tx,
                                                    &key,
                                                    RENDER,
                                                    id,
                                                    format,
                                                    scale_m,
                                                    &version,
                                                    &bytes,
                                                    pinned_version.is_some(),
                                                );
                                            }
                                            evict_render(tx, evict);
                                        });
                                        ImageItem {
                                            subject: id.clone(),
                                            kind: RENDER,
                                            format: format.to_string(),
                                            bytes,
                                            cached: false,
                                            error: None,
                                        }
                                    }
                                    Err(e) => {
                                        error_item(RENDER, id, format.to_string(), e.to_string())
                                    }
                                },
                            };
                            emit(item)?;
                        }
                    }
                    Err(e) => {
                        let msg = match pinned_version {
                            Some(version) => {
                                let mut message = format!(
                                    "render request for file {key:?} at mirrored version {version:?} failed: {e}"
                                );
                                if matches!(
                                    &e,
                                    ApiError::Http {
                                        status: 400 | 404,
                                        ..
                                    }
                                ) {
                                    message.push_str(&format!(
                                        "; no unpinned fallback is attempted. Check that this version belongs to the file and is still available, or run `figmog pull {key}` before retrying"
                                    ));
                                }
                                message
                            }
                            None => e.to_string(),
                        };
                        for id in &render_misses {
                            emit(error_item(RENDER, id, format.to_string(), msg.clone()))?;
                        }
                    }
                }
            }
        }
    }

    // A request can find stale rows even when no download is admitted.
    if !orphans.is_empty() {
        let mut plan = RenderEviction::default();
        render_cache.prune(&orphans, policy.max_bytes, &mut plan);
        if !plan.index.is_empty() || !plan.blobs.is_empty() {
            st.wtx(|tx| evict_render(tx, plan));
        }
    }

    if !fill_misses.is_empty() {
        match api {
            None => {
                for r in &fill_misses {
                    emit(error_item(
                        FILL,
                        r,
                        String::new(),
                        unavailable_reason.to_string(),
                    ))?;
                }
            }
            Some((api, key)) => match api.file_image_fills(key) {
                Ok(resp) => {
                    // Figma's own response nests under `meta.images`; tolerate
                    // a bare `images` map too (this crate's own test fixtures
                    // don't need to reproduce the wrapper exactly).
                    let url_map = resp
                        .get("meta")
                        .and_then(|m| m.get("images"))
                        .and_then(Value::as_object)
                        .or_else(|| resp.get("images").and_then(Value::as_object));
                    for r in &fill_misses {
                        let url = url_map.and_then(|m| m.get(r)).and_then(Value::as_str);
                        let item = match url {
                            None => error_item(
                                FILL,
                                r,
                                String::new(),
                                "no fill image available for this imageRef".to_string(),
                            ),
                            Some(url) => match download(url) {
                                Ok(bytes) => {
                                    let fmt = infer_fill_format(url);
                                    let key = image_key(FILL, r, "", 1000);
                                    store_image(
                                        st, &key, FILL, r, &fmt, 1000, &version, &bytes, false,
                                    );
                                    ImageItem {
                                        subject: r.clone(),
                                        kind: FILL,
                                        format: fmt,
                                        bytes,
                                        cached: false,
                                        error: None,
                                    }
                                }
                                Err(e) => error_item(FILL, r, String::new(), e.to_string()),
                            },
                        };
                        emit(item)?;
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    for r in &fill_misses {
                        emit(error_item(FILL, r, String::new(), msg.clone()))?;
                    }
                }
            },
        }
    }

    Ok(())
}

fn error_item(kind: &'static str, subject: &str, format: String, error: String) -> ImageItem {
    ImageItem {
        subject: subject.to_string(),
        kind,
        format,
        bytes: Vec::new(),
        cached: false,
        error: Some(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn store_image<P: Push<Keyed<Id, Rec>>>(
    st: &mut KeyedStream<Id, Rec, P>,
    key: &str,
    kind: &str,
    subject: &str,
    format: &str,
    scale_milli: u32,
    file_version: &str,
    bytes: &[u8],
    pinned: bool,
) {
    st.wtx(|tx| {
        upsert_image(
            tx,
            key,
            kind,
            subject,
            format,
            scale_milli,
            file_version,
            bytes,
            pinned,
        )
    });
}

#[allow(clippy::too_many_arguments)]
fn upsert_image<P: Push<Keyed<Id, Rec>>>(
    tx: &mut KeyedTx<'_, '_, '_, Id, Rec, P>,
    key: &str,
    kind: &str,
    subject: &str,
    format: &str,
    scale_milli: u32,
    file_version: &str,
    bytes: &[u8],
    pinned: bool,
) {
    let rec = ImageBlobRec {
        key_hash: key.to_string(),
        kind: kind.to_string(),
        subject: subject.to_string(),
        format: format.to_string(),
        scale_milli,
        file_version: file_version.to_string(),
        bytes: bytes.to_vec(),
    };
    tx.upsert(&Id::ImageBlob(key.to_string()), &Rec::ImageBlob(rec));
    // The marker is written (or cleared) in the same transaction as
    // the row it describes, so the two can never disagree.
    let pin_id = Id::ImagePin(key.to_string());
    if pinned {
        tx.upsert(
            &pin_id,
            &Rec::ImagePin(ImagePinRec {
                generation: RENDER_PIN_GENERATION,
                file_version: file_version.to_string(),
            }),
        );
    } else {
        tx.remove(&pin_id);
    }
}

fn upsert_render<P: Push<Keyed<Id, Rec>>>(
    tx: &mut KeyedTx<'_, '_, '_, Id, Rec, P>,
    row: &RenderIndexRec,
    bytes: &[u8],
) {
    tx.upsert(
        &Id::RenderBlob(row.sha256.clone()),
        &Rec::RenderBlob(RenderBlobRec {
            sha256: row.sha256.clone(),
            bytes: bytes.to_vec(),
        }),
    );
    tx.upsert(
        &Id::RenderIndex(row.fingerprint.clone()),
        &Rec::RenderIndex(row.clone()),
    );
}

fn evict_render<P: Push<Keyed<Id, Rec>>>(
    tx: &mut KeyedTx<'_, '_, '_, Id, Rec, P>,
    mut plan: RenderEviction,
) {
    for fp in plan.index {
        tx.remove(&Id::RenderIndex(fp));
    }
    plan.blobs.sort_unstable();
    for sha in plan.blobs {
        tx.remove(&Id::RenderBlob(sha));
    }
}

/// Distinct `imageRef` hashes among a raw node JSON's `fills` array
/// (`fills[].type == "IMAGE"`, `fills[].imageRef`) — the fill-detection
/// half of spec §5. Any other fill type (`SOLID`, `GRADIENT_*`) or a
/// missing/non-array `fills` yields nothing.
fn extract_image_refs(raw: &Value) -> Vec<String> {
    let Some(fills) = raw.get("fills").and_then(Value::as_array) else {
        return Vec::new();
    };
    fills
        .iter()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("IMAGE"))
        .filter_map(|f| f.get("imageRef").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// Best-effort format for a fill's bytes, from its download URL's file
/// extension (Figma's fills endpoint carries no format of its own — see
/// [`image_key`]'s doc comment) — informational only, defaulting to
/// `"png"` when the URL has no recognizable extension.
fn infer_fill_format(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    if let Some(idx) = path.rfind('.') {
        let ext = &path[idx + 1..];
        if !ext.is_empty() && ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return ext.to_ascii_lowercase();
        }
    }
    "png".to_string()
}

fn mime_for(format: &str) -> &'static str {
    match format.to_ascii_lowercase().as_str() {
        "svg" => "image/svg+xml",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        _ => "image/png",
    }
}

/// Build the MCP `tools/call` result for `figmog_images` (spec §5):
/// content is always `[manifest text block, per-item blocks...]` — the
/// manifest first and always text, so a socket-routed CLI client (see
/// `cli::images`) can find it at `content[0]` unambiguously regardless of
/// how many (if any) data-bearing blocks follow. Per successful item, in
/// the same order as `items`:
///
/// - **SVG** (`item.format` case-insensitively `"svg"`) ships as a
///   **`text`** block carrying the raw markup verbatim — never base64 nor
///   `image/svg+xml` (spec ruling): raw SVG text is more directly useful
///   to an agent generating HTML/CSS than an opaque image blob, and MCP
///   clients render `image/svg+xml` image blocks inconsistently. The
///   block also carries a `mimeType: "image/svg+xml"` field (informational
///   only — MCP's `text` content type doesn't define one) so a consumer
///   can tell an actual-SVG-content block apart from an oversized note
///   below without guessing from prose.
/// - **Every other format** ships as an `image` block, base64-encoded.
///
/// Either way, over [`CONTENT_SIZE_CAP`] (measured on the *encoded*
/// payload — the block's own `text`/`data` string — not the raw byte
/// count; see that constant's doc comment) gets a plain text note instead
/// (no `mimeType`, the marker above's absence is what makes it
/// distinguishable from a real SVG block), pointing at `figmog images
/// --out`. An error item gets neither — its manifest entry already
/// carries the reason.
pub fn to_mcp_content(items: &[ImageItem]) -> Value {
    let manifest: Vec<Value> = items.iter().map(ImageItem::manifest_entry).collect();
    let mut content = vec![json!({
        "type": "text",
        "text": serde_json::to_string(&manifest).unwrap_or_default(),
    })];
    for item in items {
        if item.error.is_some() {
            continue;
        }
        let subject_key = if item.kind == RENDER { "id" } else { "ref" };
        let is_svg = item.format.eq_ignore_ascii_case("svg");

        // Non-standard extra field(s) on every arm below, ignored by MCP
        // clients that don't know them — let a socket-routed CLI caller
        // (`cli::images`, the only consumer that reads them) match a
        // block back to its manifest row, and tell payload from note
        // apart, without relying on content order alone (an oversized
        // item's block sits at the same position a payload block would).
        let mut block = if is_svg {
            let text = String::from_utf8_lossy(&item.bytes).into_owned();
            if text.len() <= CONTENT_SIZE_CAP {
                serde_json::Map::from_iter([
                    ("type".to_string(), json!("text")),
                    ("text".to_string(), json!(text)),
                    ("mimeType".to_string(), json!(mime_for(&item.format))),
                ])
            } else {
                oversized_note(item, subject_key, text.len())
            }
        } else {
            let encoded = base64_encode(&item.bytes);
            if encoded.len() <= CONTENT_SIZE_CAP {
                serde_json::Map::from_iter([
                    ("type".to_string(), json!("image")),
                    ("data".to_string(), json!(encoded)),
                    ("mimeType".to_string(), json!(mime_for(&item.format))),
                ])
            } else {
                oversized_note(item, subject_key, encoded.len())
            }
        };
        block.insert(subject_key.to_string(), json!(item.subject));
        content.push(Value::Object(block));
    }
    json!({"content": content, "isError": false})
}

/// The "too large to inline" text block for one item — deliberately never
/// carries a `mimeType` field, the signal [`to_mcp_content`]'s consumers
/// use to tell "this text block IS the payload" (an SVG success) from
/// "this text block is a note" (this function's output).
/// `encoded_len` is whatever [`to_mcp_content`] actually measured against
/// [`CONTENT_SIZE_CAP`] (an encoded byte count, not necessarily
/// `item.bytes.len()` — see that function's own doc comment).
fn oversized_note(
    item: &ImageItem,
    subject_key: &str,
    encoded_len: usize,
) -> serde_json::Map<String, Value> {
    serde_json::Map::from_iter([
        ("type".to_string(), json!("text")),
        (
            "text".to_string(),
            json!(format!(
                "{} {}={} is {encoded_len} bytes encoded, over the 1MB inline cap — run `figmog images {} --out <dir>` to download it to disk.",
                item.kind, subject_key, item.subject, item.subject
            )),
        ),
    ])
}

// ---- base64 (no crate dependency — see `api::download_bytes`'s doc
// comment for why the MCP wire format needs base64 at all) ----

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHABET[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    fn val(b: u8) -> Result<u32, String> {
        match b {
            b'A'..=b'Z' => Ok((b - b'A') as u32),
            b'a'..=b'z' => Ok((b - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((b - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte: {b}")),
        }
    }
    let s = s.trim();
    if !s.len().is_multiple_of(4) {
        return Err("base64 input length must be a multiple of 4".to_string());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|&&b| b == b'=').count();
        let mut n: u32 = 0;
        for &b in chunk {
            n <<= 6;
            if b != b'=' {
                n |= val(b)?;
            }
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    use crate::api::FileMetaResp;
    use crate::model::NodeRec;

    // ---- image_key ----

    #[test]
    fn image_key_is_deterministic() {
        assert_eq!(
            image_key(RENDER, "1:2", "png", 1000),
            image_key(RENDER, "1:2", "png", 1000)
        );
    }

    #[test]
    fn image_key_distinguishes_kind_subject_format_and_scale() {
        let base = image_key(RENDER, "1:2", "png", 1000);
        assert_ne!(base, image_key(FILL, "1:2", "png", 1000));
        assert_ne!(base, image_key(RENDER, "1:3", "png", 1000));
        assert_ne!(base, image_key(RENDER, "1:2", "svg", 1000));
        assert_ne!(base, image_key(RENDER, "1:2", "png", 2000));
    }

    #[test]
    fn image_key_distinguishes_boundary_shift() {
        // Same separator-discipline proof as `cache::cache_key`'s own test.
        assert_ne!(
            image_key("ab", "c", "", 1000),
            image_key("a", "bc", "", 1000)
        );
    }

    #[test]
    fn scale_milli_defaults_to_1000_and_rounds() {
        assert_eq!(scale_milli(None), 1000);
        assert_eq!(scale_milli(Some(1.0)), 1000);
        assert_eq!(scale_milli(Some(1.5)), 1500);
        assert_eq!(scale_milli(Some(0.333)), 333);
    }

    #[test]
    fn normalize_ids_dedups_and_normalizes_dash_form() {
        let ids = vec!["0-1".to_string(), "0:1".to_string(), "1-2".to_string()];
        assert_eq!(
            normalize_ids(&ids),
            vec!["0:1".to_string(), "1:2".to_string()]
        );
    }

    // ---- extract_image_refs / infer_fill_format ----

    #[test]
    fn extract_image_refs_finds_image_fills_and_ignores_others() {
        let raw = json!({
            "fills": [
                {"type": "SOLID", "color": {"r": 1}},
                {"type": "IMAGE", "imageRef": "abc123"},
                {"type": "IMAGE", "imageRef": "def456"},
            ]
        });
        let mut refs = extract_image_refs(&raw);
        refs.sort();
        assert_eq!(refs, vec!["abc123".to_string(), "def456".to_string()]);
    }

    #[test]
    fn extract_image_refs_empty_when_no_fills() {
        assert_eq!(extract_image_refs(&json!({})), Vec::<String>::new());
    }

    #[test]
    fn infer_fill_format_reads_the_url_extension() {
        assert_eq!(infer_fill_format("https://s3/x/y.jpg?sig=1"), "jpg");
        assert_eq!(infer_fill_format("https://s3/x/y.PNG"), "png");
        assert_eq!(infer_fill_format("https://s3/x/y"), "png");
    }

    // ---- base64 ----

    #[test]
    fn base64_round_trips_classic_vectors() {
        for (raw, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(raw.as_bytes()), encoded, "encode {raw:?}");
            assert_eq!(
                base64_decode(encoded).unwrap(),
                raw.as_bytes().to_vec(),
                "decode {encoded:?}"
            );
        }
    }

    // ---- manifest_entry / to_mcp_content ----

    #[test]
    fn manifest_entry_uses_id_for_render_and_ref_for_fill() {
        let render = ImageItem {
            subject: "1:2".into(),
            kind: RENDER,
            format: "png".into(),
            bytes: vec![1, 2, 3],
            cached: false,
            error: None,
        };
        assert_eq!(
            render.manifest_entry(),
            json!({"id": "1:2", "kind": "render", "format": "png", "bytes": 3, "cached": false})
        );

        let fill = ImageItem {
            subject: "abc".into(),
            kind: FILL,
            format: "jpg".into(),
            bytes: vec![],
            cached: true,
            error: Some("boom".into()),
        };
        assert_eq!(
            fill.manifest_entry(),
            json!({"ref": "abc", "kind": "fill", "format": "jpg", "bytes": 0, "cached": true, "error": "boom"})
        );
    }

    #[test]
    fn to_mcp_content_orders_manifest_first_then_images_skipping_errors_and_oversized() {
        let ok = ImageItem {
            subject: "1:2".into(),
            kind: RENDER,
            format: "png".into(),
            bytes: vec![1, 2, 3],
            cached: false,
            error: None,
        };
        let failed = ImageItem {
            subject: "1:3".into(),
            kind: RENDER,
            format: "png".into(),
            bytes: vec![],
            cached: false,
            error: Some("rate limited".into()),
        };
        let oversized = ImageItem {
            subject: "1:4".into(),
            kind: RENDER,
            format: "png".into(),
            bytes: vec![0u8; CONTENT_SIZE_CAP + 1],
            cached: false,
            error: None,
        };
        let out = to_mcp_content(&[ok.clone(), failed, oversized]);
        let content = out["content"].as_array().unwrap();
        // manifest first, always text
        assert_eq!(content[0]["type"], json!("text"));
        let manifest: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(manifest.as_array().unwrap().len(), 3);
        // one image block for the successful, under-cap item, tagged with
        // its node id so a socket-routed CLI caller can match it back up.
        assert_eq!(content[1]["type"], json!("image"));
        assert_eq!(content[1]["mimeType"], json!("image/png"));
        assert_eq!(content[1]["data"], json!(base64_encode(&ok.bytes)));
        assert_eq!(content[1]["id"], json!("1:2"));
        // one text note for the oversized item, also tagged; nothing at
        // all for the error item.
        assert_eq!(content[2]["type"], json!("text"));
        assert!(content[2]["text"].as_str().unwrap().contains("--out"));
        assert_eq!(content[2]["id"], json!("1:4"));
        assert_eq!(content.len(), 3);
        assert_eq!(out["isError"], json!(false));
    }

    /// I2: the cap must bound the *encoded* payload, not the raw byte
    /// count — 800,000 raw bytes is comfortably under
    /// `CONTENT_SIZE_CAP` (1,048,576), but base64's ~4/3 inflation (RFC
    /// 4648) pushes the actual `data` string this item would ship as over
    /// it, so it must still fall back to the oversized note.
    #[test]
    fn to_mcp_content_caps_on_encoded_length_not_raw_bytes() {
        let raw_len = 800_000;
        assert!(raw_len <= CONTENT_SIZE_CAP, "sanity: raw is under the cap");
        let encoded_len = base64_encode(&vec![0u8; raw_len]).len();
        assert!(
            encoded_len > CONTENT_SIZE_CAP,
            "sanity: encoded crosses the cap"
        );

        let item = ImageItem {
            subject: "1:2".into(),
            kind: RENDER,
            format: "png".into(),
            bytes: vec![0u8; raw_len],
            cached: false,
            error: None,
        };
        let out = to_mcp_content(&[item]);
        let content = out["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(
            content[1]["type"],
            json!("text"),
            "must fall back to the oversized note, not an image block, once the encoded size crosses the cap"
        );
        assert!(
            content[1]["mimeType"].is_null(),
            "an oversized note must never carry mimeType — that field is the payload marker"
        );
    }

    /// SVG ruling: an SVG render ships as raw markup in a `text` block
    /// (never base64/`image/svg+xml`), tagged with `mimeType:
    /// "image/svg+xml"` so a consumer can tell it apart from an oversized
    /// note (also `text`, but with no `mimeType`).
    #[test]
    fn to_mcp_content_ships_svg_as_raw_text_markup_not_base64_image() {
        let svg = "<svg><rect/></svg>";
        let item = ImageItem {
            subject: "1:2".into(),
            kind: RENDER,
            format: "svg".into(),
            bytes: svg.as_bytes().to_vec(),
            cached: false,
            error: None,
        };
        let out = to_mcp_content(&[item]);
        let content = out["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], json!("text"));
        assert_eq!(content[1]["text"], json!(svg));
        assert_eq!(content[1]["mimeType"], json!("image/svg+xml"));
        assert_eq!(content[1]["id"], json!("1:2"));
    }

    /// SVG ruling, size-cap half: the cap still applies to SVG text, same
    /// encoded-length comparison — for SVG there's no base64 step, so
    /// "encoded length" is just the markup's own UTF-8 byte length.
    #[test]
    fn to_mcp_content_oversized_svg_falls_back_to_a_note_without_mimetype() {
        let item = ImageItem {
            subject: "1:2".into(),
            kind: RENDER,
            format: "svg".into(),
            bytes: vec![b'a'; CONTENT_SIZE_CAP + 1],
            cached: false,
            error: None,
        };
        let out = to_mcp_content(&[item]);
        let content = out["content"].as_array().unwrap();
        assert_eq!(content[1]["type"], json!("text"));
        assert!(
            content[1]["mimeType"].is_null(),
            "an oversized SVG note must not carry mimeType either"
        );
        assert!(content[1]["text"].as_str().unwrap().contains("--out"));
    }

    // ---- scan + resolve: scripted FigmaApi fake ----

    /// Pops one scripted response per call (same pattern as
    /// `watch::tests::Script`), and records every call it received so
    /// tests can assert on dedup/call counts.
    struct Script {
        render_responses: RefCell<Vec<Result<Value, ApiError>>>,
        fills_responses: RefCell<Vec<Result<Value, ApiError>>>,
        render_calls: RefCell<Vec<Vec<String>>>,
        render_versions: RefCell<Vec<Option<String>>>,
        fills_calls: RefCell<u32>,
    }
    impl Script {
        fn new() -> Self {
            Script {
                render_responses: RefCell::new(Vec::new()),
                fills_responses: RefCell::new(Vec::new()),
                render_calls: RefCell::new(Vec::new()),
                render_versions: RefCell::new(Vec::new()),
                fills_calls: RefCell::new(0),
            }
        }
    }
    impl FigmaApi for Script {
        fn file_meta(&self, _key: &str) -> Result<FileMetaResp, ApiError> {
            unimplemented!("not exercised by images::resolve")
        }
        fn file(&self, _key: &str, _geometry: bool) -> Result<Value, ApiError> {
            unimplemented!("not exercised by images::resolve")
        }
        fn images_render(
            &self,
            _key: &str,
            ids: &[String],
            _format: &str,
            _scale: Option<f64>,
            version: Option<&str>,
        ) -> Result<Value, ApiError> {
            self.render_calls.borrow_mut().push(ids.to_vec());
            self.render_versions
                .borrow_mut()
                .push(version.map(str::to_string));
            self.render_responses.borrow_mut().remove(0)
        }
        fn file_image_fills(&self, _key: &str) -> Result<Value, ApiError> {
            *self.fills_calls.borrow_mut() += 1;
            self.fills_responses.borrow_mut().remove(0)
        }
    }

    #[allow(clippy::type_complexity)]
    fn downloader(
        bytes: HashMap<String, Vec<u8>>,
    ) -> (
        impl Fn(&str) -> Result<Vec<u8>, ApiError>,
        std::rc::Rc<RefCell<u32>>,
    ) {
        let calls = std::rc::Rc::new(RefCell::new(0u32));
        let calls2 = calls.clone();
        let f = move |url: &str| -> Result<Vec<u8>, ApiError> {
            *calls2.borrow_mut() += 1;
            bytes
                .get(url)
                .cloned()
                .ok_or_else(|| ApiError::Network(format!("no fixture bytes for {url}")))
        };
        (f, calls)
    }

    fn insert_node<P: Push<Keyed<Id, Rec>>>(
        st: &mut KeyedStream<Id, Rec, P>,
        node_id: &str,
        raw: Value,
    ) {
        st.wtx(|tx| {
            tx.upsert(
                &Id::Node(node_id.to_string()),
                &Rec::Node(NodeRec {
                    id: node_id.to_string(),
                    parent_id: Some("0:1".into()),
                    child_index: 0,
                    page_id: "0:1".into(),
                    node_type: "RECTANGLE".into(),
                    name: "N".into(),
                    visible: true,
                    text: None,
                    component_id: None,
                    component_properties: vec![],
                    property_definitions: None,
                    style_refs: vec![],
                    bound_variables: vec![],
                    abs_bounds: None,
                    raw: raw.to_string(),
                }),
            );
        });
    }

    fn insert_meta<P: Push<Keyed<Id, Rec>>>(st: &mut KeyedStream<Id, Rec, P>, version: &str) {
        st.wtx(|tx| {
            tx.upsert(
                &Id::Meta,
                &Rec::Meta(crate::model::FileMeta {
                    name: "F".into(),
                    version: version.to_string(),
                    last_modified: "t".into(),
                    synced_at_unix_ms: 0,
                }),
            );
        });
    }

    /// Seed `rec` under `key` together with a valid render pin marker
    /// (current generation, matching `file_version`), so the marker check
    /// passes and only `rec`'s own identity fields can reject a hit.
    fn seed_pinned_row<P: Push<Keyed<Id, Rec>>>(
        st: &mut KeyedStream<Id, Rec, P>,
        key: String,
        rec: ImageBlobRec,
    ) {
        st.wtx(|tx| {
            tx.upsert(
                &Id::ImagePin(key.clone()),
                &Rec::ImagePin(ImagePinRec {
                    generation: RENDER_PIN_GENERATION,
                    file_version: rec.file_version.clone(),
                }),
            );
            tx.upsert(&Id::ImageBlob(key), &Rec::ImageBlob(rec));
        });
    }

    // ---- I-3-style collision safety (mirrors cache.rs's own test) ----

    /// A row that collides on `image_key`'s hash but actually belongs to a
    /// different `(kind, subject)` pair must read as a miss, not get
    /// served as a different item's bytes — exactly the guarantee
    /// `cache::lookup`'s own collision test proves for `proxy_cache`.
    #[test]
    fn scan_misses_on_collision_where_key_matches_but_kind_and_subject_dont() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_meta(&mut st, "100");

        let requested_id = "1:2".to_string();
        let key = image_key(RENDER, &requested_id, "png", 1000);
        // Constructed directly under the exact key a render lookup for
        // `requested_id` will compute, but tagged as a *fill* for a
        // different subject — exactly what a real FNV-64 collision would
        // look like, without needing to actually find one.
        let colliding = ImageBlobRec {
            key_hash: key.clone(),
            kind: FILL.to_string(),
            subject: "some-other-ref".to_string(),
            format: "jpg".to_string(),
            scale_milli: 1000,
            file_version: "100".to_string(),
            bytes: vec![9, 9, 9],
        };
        seed_pinned_row(&mut st, key, colliding);

        let ids = vec![requested_id.clone()];
        let scanned = st.rtx(|readers| {
            crate::with_scan_readers!(readers, |r| scan(
                &r,
                &ids,
                "png",
                1000,
                RenderPolicy::default()
            ))
        });
        assert!(
            !scanned.render_hits.contains_key(&requested_id),
            "a key-hash collision must never be served as a cache hit"
        );
    }

    /// Same collision guarantee, the render-specific half: a row under the
    /// right key with the *right* kind/subject but a different requested
    /// format or scale must still read as a miss — `image_key` folds
    /// format/scale into the hash, but a real collision could still land
    /// two distinct `(format, scale)` requests on the same bucket.
    #[test]
    fn scan_render_hit_requires_matching_format_and_scale() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_meta(&mut st, "100");

        let requested_id = "1:2".to_string();
        let key = image_key(RENDER, &requested_id, "png", 1000);
        let colliding = ImageBlobRec {
            key_hash: key.clone(),
            kind: RENDER.to_string(),
            subject: requested_id.clone(),
            format: "svg".to_string(), // requested "png"
            scale_milli: 2000,         // requested 1000
            file_version: "100".to_string(),
            bytes: vec![9, 9, 9],
        };
        seed_pinned_row(&mut st, key, colliding);

        let ids = vec![requested_id.clone()];
        let scanned = st.rtx(|readers| {
            crate::with_scan_readers!(readers, |r| scan(
                &r,
                &ids,
                "png",
                1000,
                RenderPolicy::default()
            ))
        });
        assert!(
            !scanned.render_hits.contains_key(&requested_id),
            "a format/scale mismatch under the same key must never be served"
        );
    }

    #[test]
    fn scan_rejects_wrong_pin_generation_and_version_independently() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_meta(&mut st, "100");
        let ids = vec!["1:2".to_string()];
        let key = image_key(RENDER, "1:2", "png", 1000);
        store_image(&mut st, &key, RENDER, "1:2", "png", 1000, "100", &[1], true);

        for (generation, version, expect_hit) in [
            (RENDER_PIN_GENERATION, "100", true),
            (RENDER_PIN_GENERATION - 1, "100", false),
            (RENDER_PIN_GENERATION + 1, "100", false),
            (RENDER_PIN_GENERATION, "99", false),
        ] {
            st.wtx(|tx| {
                tx.upsert(
                    &Id::ImagePin(key.clone()),
                    &Rec::ImagePin(ImagePinRec {
                        generation,
                        file_version: version.to_string(),
                    }),
                );
            });
            let scanned = st.rtx(|readers| {
                crate::with_scan_readers!(readers, |r| scan(
                    &r,
                    &ids,
                    "png",
                    1000,
                    RenderPolicy::default()
                ))
            });
            assert_eq!(
                scanned.render_hits.contains_key("1:2"),
                expect_hit,
                "pin generation={generation}, version={version}"
            );
        }
    }

    /// `scan` then `resolve`, exactly the two-step call every production
    /// call site makes (this module's own doc comment) — the one seam
    /// this test suite proves end to end.
    macro_rules! scan_and_resolve {
        ($st:expr, $api:expr, $download:expr, $ids:expr, $format:expr, $scale:expr) => {
            scan_and_resolve!(
                $st,
                $api,
                $download,
                $ids,
                $format,
                $scale,
                RenderPolicy::default()
            )
        };
        ($st:expr, $api:expr, $download:expr, $ids:expr, $format:expr, $scale:expr, $policy:expr) => {{
            let scanned = $st.rtx(|readers| {
                crate::with_scan_readers!(readers, |r| scan(
                    &r,
                    $ids,
                    $format,
                    scale_milli($scale),
                    $policy
                ))
            });
            resolve(
                &mut $st,
                scanned,
                $api,
                $download,
                Some("FILE"),
                $ids,
                $format,
                $scale,
            )
        }};
    }

    #[test]
    fn resolve_render_miss_downloads_and_caches_then_a_repeat_call_hits_cache_with_zero_api_calls()
    {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_node(&mut st, "1:2", json!({}));
        insert_meta(&mut st, "100");

        let script = Script::new();
        script
            .render_responses
            .borrow_mut()
            .push(Ok(json!({"images": {"1:2": "https://s3/render.png"}})));
        let (download, download_calls) = downloader(HashMap::from([(
            "https://s3/render.png".to_string(),
            vec![1, 2, 3, 4],
        )]));

        let ids = vec!["1:2".to_string()];
        let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].bytes, vec![1, 2, 3, 4]);
        assert!(!items[0].cached);
        assert!(items[0].error.is_none());
        assert_eq!(*download_calls.borrow(), 1);
        assert_eq!(script.render_calls.borrow().len(), 1);

        // Second call: cache hit. `Script`'s render_responses is now empty,
        // so a second `images_render` call would panic on `.remove(0)` —
        // proving zero API calls happened, not just asserting a counter.
        let items2 = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        assert_eq!(items2.len(), 1);
        assert_eq!(items2[0].bytes, vec![1, 2, 3, 4]);
        assert!(items2[0].cached);
        assert_eq!(
            *download_calls.borrow(),
            1,
            "cache hit must not re-download"
        );
    }

    #[test]
    fn resolve_detects_fill_image_refs_and_fetches_the_map_at_most_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_node(
            &mut st,
            "1:2",
            json!({"fills": [{"type": "IMAGE", "imageRef": "hash1"}]}),
        );
        insert_meta(&mut st, "100");

        let script = Script::new();
        script
            .render_responses
            .borrow_mut()
            .push(Ok(json!({"images": {"1:2": "https://s3/render.png"}})));
        script.fills_responses.borrow_mut().push(Ok(
            json!({"meta": {"images": {"hash1": "https://s3/fill.jpg"}}}),
        ));
        let (download, _calls) = downloader(HashMap::from([
            ("https://s3/render.png".to_string(), vec![9]),
            ("https://s3/fill.jpg".to_string(), vec![5, 5, 5]),
        ]));

        let ids = vec!["1:2".to_string()];
        let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        assert_eq!(items.len(), 2, "one render + one fill");
        let fill = items.iter().find(|i| i.kind == FILL).unwrap();
        assert_eq!(fill.subject, "hash1");
        assert_eq!(fill.bytes, vec![5, 5, 5]);
        assert_eq!(fill.format, "jpg");
        assert_eq!(*script.fills_calls.borrow(), 1);

        // Cache hit path for the fill: `fills_responses` is now empty, so a
        // second call would panic if the fill map were re-fetched.
        let items2 = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        let fill2 = items2.iter().find(|i| i.kind == FILL).unwrap();
        assert!(fill2.cached);
        assert_eq!(*script.fills_calls.borrow(), 1);
    }

    #[test]
    fn resolve_records_a_missing_render_url_as_a_per_item_error_without_failing_other_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_node(&mut st, "1:2", json!({}));
        insert_node(&mut st, "1:3", json!({}));
        insert_meta(&mut st, "100");

        let script = Script::new();
        // Figma omits 1:3 from the map — not renderable.
        script
            .render_responses
            .borrow_mut()
            .push(Ok(json!({"images": {"1:2": "https://s3/render.png"}})));
        let (download, _calls) = downloader(HashMap::from([(
            "https://s3/render.png".to_string(),
            vec![7],
        )]));

        let ids = vec!["1:2".to_string(), "1:3".to_string()];
        let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        assert_eq!(items.len(), 2);
        let ok = items.iter().find(|i| i.subject == "1:2").unwrap();
        assert!(ok.error.is_none());
        assert_eq!(ok.bytes, vec![7]);
        let missing = items.iter().find(|i| i.subject == "1:3").unwrap();
        assert!(missing.error.is_some());
        assert!(missing.bytes.is_empty());
    }

    #[test]
    fn resolve_without_api_serves_cache_hits_and_marks_misses_with_the_no_token_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_node(&mut st, "1:2", json!({}));
        insert_node(&mut st, "1:3", json!({}));
        insert_meta(&mut st, "100");
        // Pre-seed a cache hit for 1:2 directly (as if fetched earlier).
        {
            let key = image_key(RENDER, "1:2", "png", 1000);
            store_image(
                &mut st,
                &key,
                RENDER,
                "1:2",
                "png",
                1000,
                "100",
                &[1, 1],
                true,
            );
        }
        let (download, download_calls) = downloader(HashMap::new());

        let ids = vec!["1:2".to_string(), "1:3".to_string()];
        let items = scan_and_resolve!(st, None, &download, &ids, "png", None);
        assert_eq!(items.len(), 2);
        let cached = items.iter().find(|i| i.subject == "1:2").unwrap();
        assert!(cached.cached);
        assert_eq!(cached.bytes, vec![1, 1]);
        let miss = items.iter().find(|i| i.subject == "1:3").unwrap();
        assert_eq!(miss.error.as_deref(), Some(NO_TOKEN_MSG));
        let message = miss.error.as_deref().unwrap();
        assert!(message.contains("empty FIGMA_TOKEN disables saved credentials"));
        assert!(message.contains("unset it to use saved credentials"));
        assert!(message.contains("figmog auth login"));
        assert!(message.contains("set FIGMA_TOKEN"));
        assert_eq!(*download_calls.borrow(), 0);
    }

    #[test]
    fn unverified_renders_without_credentials_or_identity_explain_how_to_refresh() {
        for legacy_pin in [
            None,
            Some(ImagePinRec {
                generation: 1,
                file_version: "100".to_string(),
            }),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut st = crate::open_store!(dir.path().join("db"));
            insert_meta(&mut st, "100");
            let key = image_key(RENDER, "1:2", "png", 1000);
            let legacy = ImageBlobRec {
                key_hash: key.clone(),
                kind: RENDER.to_string(),
                subject: "1:2".to_string(),
                format: "png".to_string(),
                scale_milli: 1000,
                file_version: "100".to_string(),
                bytes: vec![7, 7, 7],
            };
            st.wtx(|tx| {
                tx.upsert(&Id::ImageBlob(key.clone()), &Rec::ImageBlob(legacy.clone()));
                if let Some(pin) = &legacy_pin {
                    tx.upsert(&Id::ImagePin(key.clone()), &Rec::ImagePin(pin.clone()));
                }
            });
            store_image(
                &mut st,
                &image_key(RENDER, "1:3", "png", 1000),
                RENDER,
                "1:3",
                "png",
                1000,
                "100",
                &[1],
                true,
            );
            let ids = vec!["1:2".to_string(), "1:3".to_string(), "1:4".to_string()];
            let script = Script::new();
            let (download, calls) = downloader(HashMap::new());
            for (api, file_key) in [
                (None, Some("FILE")),
                (None, None),
                (Some(&script as &dyn FigmaApi), None),
            ] {
                let scanned = st.rtx(|readers| {
                    crate::with_scan_readers!(readers, |r| scan(
                        &r,
                        &ids,
                        "png",
                        1000,
                        RenderPolicy::default()
                    ))
                });
                let items = resolve(
                    &mut st, scanned, api, &download, file_key, &ids, "png", None,
                );
                let error = items[0].error.as_deref().unwrap();
                assert!(
                    error.contains("cached render bytes lack a valid version pin"),
                    "{error}"
                );
                assert!(error.contains("existing bytes remain on disk"), "{error}");
                assert!(error.contains("figmog images"), "{error}");
                assert!(!items[0].cached);
                assert!(items[0].bytes.is_empty());
                if file_key.is_some() {
                    assert!(error.contains(NO_TOKEN_MSG), "{error}");
                    assert!(
                        error.contains("restart any running `figmog serve`"),
                        "{error}"
                    );
                    assert!(error.contains("updated environment"), "{error}");
                    assert!(error.contains("`FIGMA_TOKEN`"), "{error}");
                    assert!(!error.contains("--db"), "{error}");
                    assert_eq!(items[2].error.as_deref(), Some(NO_TOKEN_MSG));
                } else {
                    assert!(error.contains("--db cannot refresh"), "{error}");
                    assert!(error.contains("figmog pull"), "{error}");
                    assert_eq!(items[2].error.as_deref(), Some(NO_FILE_KEY_MSG));
                }
                assert!(items[1].cached);
                assert_eq!(items[1].bytes, vec![1]);
                assert!(items[1].error.is_none());
                assert_eq!(
                    st.get(&Id::ImageBlob(key.clone())),
                    Some(Rec::ImageBlob(legacy.clone()))
                );
                assert_eq!(
                    st.get(&Id::ImagePin(key.clone())),
                    legacy_pin.clone().map(Rec::ImagePin)
                );
            }
            assert_eq!(*calls.borrow(), 0);
            assert!(script.render_calls.borrow().is_empty());
            assert_eq!(*script.fills_calls.borrow(), 0);
        }
    }

    /// NWS-2960: a render requested while the mirror is at "100" asks
    /// Figma for version "100" — even if Figma's latest has since moved on
    /// — and the cached row is labelled and marked with that same version.
    #[test]
    fn resolve_pins_the_render_request_to_the_mirrored_version_and_marks_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_node(&mut st, "1:2", json!({}));
        insert_meta(&mut st, "100");

        let script = Script::new();
        script
            .render_responses
            .borrow_mut()
            .push(Ok(json!({"images": {"1:2": "https://s3/v100.png"}})));
        let (download, _calls) = downloader(HashMap::from([(
            "https://s3/v100.png".to_string(),
            vec![1, 0, 0],
        )]));

        let ids = vec!["1:2".to_string()];
        let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        assert_eq!(items[0].bytes, vec![1, 0, 0]);
        assert_eq!(
            *script.render_versions.borrow(),
            vec![Some("100".to_string())],
            "the render request must carry the mirrored version"
        );

        let key = image_key(RENDER, "1:2", "png", 1000);
        let (row, pin) = st.rtx(|(_, _, _, _, _, _, _, _, _, images, pins, _, _, _)| {
            (images.get(&key), pins.get(&key))
        });
        assert_eq!(row.unwrap().file_version, "100");
        assert_eq!(
            pin,
            Some(ImagePinRec {
                generation: RENDER_PIN_GENERATION,
                file_version: "100".to_string(),
            })
        );
    }

    #[test]
    fn resolve_without_a_mirrored_version_never_writes_a_pin_or_reuses_the_render() {
        for has_meta in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut st = crate::open_store!(dir.path().join("db"));
            if has_meta {
                insert_meta(&mut st, "");
            }
            let key = image_key(RENDER, "1:2", "png", 1000);
            // A previous marker must be cleared when an unpinned fetch
            // overwrites its row, as well as not being created afresh.
            st.wtx(|tx| {
                tx.upsert(
                    &Id::ImagePin(key.clone()),
                    &Rec::ImagePin(ImagePinRec {
                        generation: RENDER_PIN_GENERATION,
                        file_version: "100".to_string(),
                    }),
                );
            });
            let script = Script::new();
            for _ in 0..2 {
                script
                    .render_responses
                    .borrow_mut()
                    .push(Ok(json!({"images": {"1:2": "https://s3/latest.png"}})));
            }
            let (download, calls) = downloader(HashMap::from([(
                "https://s3/latest.png".to_string(),
                vec![9],
            )]));
            let ids = vec!["1:2".to_string()];
            for _ in 0..2 {
                let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
                assert_eq!(items[0].bytes, vec![9]);
                assert!(!items[0].cached);
                let (row, pin) = st.rtx(|(_, _, _, _, _, _, _, _, _, images, pins, ..)| {
                    (images.get(&key), pins.get(&key))
                });
                assert_eq!(row.unwrap().file_version, "");
                assert_eq!(pin, None, "an unpinned response cannot gain a valid pin");
            }
            assert_eq!(*script.render_versions.borrow(), vec![None, None]);
            assert_eq!(*calls.borrow(), 2);
        }
    }

    #[test]
    fn a_rejected_pinned_render_reports_the_version_without_retrying_unpinned() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_meta(&mut st, "unavailable-version");
        let script = Script::new();
        script
            .render_responses
            .borrow_mut()
            .push(Err(ApiError::Http {
                status: 400,
                msg: "version not found".to_string(),
            }));
        let (download, calls) = downloader(HashMap::new());
        let ids = vec!["1:2".to_string()];
        let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        let error = items[0].error.as_deref().unwrap();
        assert!(error.contains("file \"FILE\""), "{error}");
        assert!(error.contains("unavailable-version"), "{error}");
        assert!(error.contains("version not found"), "{error}");
        assert!(error.contains("no unpinned fallback"), "{error}");
        assert!(error.contains("figmog pull FILE"), "{error}");
        assert!(items[0].bytes.is_empty());
        assert_eq!(*calls.borrow(), 0);
        assert_eq!(
            *script.render_versions.borrow(),
            vec![Some("unavailable-version".to_string())]
        );
        let key = image_key(RENDER, "1:2", "png", 1000);
        assert!(st.get(&Id::ImageBlob(key.clone())).is_none());
        assert!(st.get(&Id::ImagePin(key)).is_none());
    }

    /// NWS-2960 upgrade path: a render row an older binary stored (fetched
    /// unpinned, so possibly showing a newer design than its "100" label)
    /// carries no pin marker. It must be refetched, not served — and the
    /// refetched row is marked, so the next request is a normal hit.
    #[test]
    fn an_unmarked_legacy_render_row_is_refetched_instead_of_served() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_node(
            &mut st,
            "1:2",
            json!({"fills": [{"type": "IMAGE", "imageRef": "hash1"}]}),
        );
        insert_meta(&mut st, "100");
        let render_key = image_key(RENDER, "1:2", "png", 1000);
        let fill_key = image_key(FILL, "hash1", "", 1000);
        st.wtx(|tx| {
            // Falsely labelled legacy render: same version, no marker.
            tx.upsert(
                &Id::ImageBlob(render_key.clone()),
                &Rec::ImageBlob(ImageBlobRec {
                    key_hash: render_key.clone(),
                    kind: RENDER.to_string(),
                    subject: "1:2".to_string(),
                    format: "png".to_string(),
                    scale_milli: 1000,
                    file_version: "100".to_string(),
                    bytes: vec![6, 6, 6],
                }),
            );
            // Legacy fill row: content-addressed, stays valid unmarked.
            tx.upsert(
                &Id::ImageBlob(fill_key.clone()),
                &Rec::ImageBlob(ImageBlobRec {
                    key_hash: fill_key.clone(),
                    kind: FILL.to_string(),
                    subject: "hash1".to_string(),
                    format: "jpg".to_string(),
                    scale_milli: 1000,
                    file_version: "100".to_string(),
                    bytes: vec![5, 5],
                }),
            );
        });

        let script = Script::new();
        script
            .render_responses
            .borrow_mut()
            .push(Ok(json!({"images": {"1:2": "https://s3/v100.png"}})));
        let (download, download_calls) = downloader(HashMap::from([(
            "https://s3/v100.png".to_string(),
            vec![1, 0, 0],
        )]));

        let ids = vec!["1:2".to_string()];
        let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        let render = items.iter().find(|i| i.kind == RENDER).unwrap();
        assert!(!render.cached, "an unmarked legacy render must be a miss");
        assert_eq!(render.bytes, vec![1, 0, 0]);
        assert_eq!(
            *script.render_versions.borrow(),
            vec![Some("100".to_string())]
        );
        let fill = items.iter().find(|i| i.kind == FILL).unwrap();
        assert!(fill.cached, "an unmarked fill row is still a hit");
        assert_eq!(fill.bytes, vec![5, 5]);
        assert_eq!(*script.fills_calls.borrow(), 0);

        // Repeat: the refetched row is marked, so it's a hit with zero
        // API calls (`render_responses` is empty — a call would panic).
        let items2 = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        let render2 = items2.iter().find(|i| i.kind == RENDER).unwrap();
        assert!(render2.cached);
        assert_eq!(render2.bytes, vec![1, 0, 0]);
        assert_eq!(*download_calls.borrow(), 1);
    }

    #[test]
    fn resolve_records_a_429_uniformly_across_every_render_miss() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        insert_node(&mut st, "1:2", json!({}));
        insert_meta(&mut st, "100");

        let script = Script::new();
        script
            .render_responses
            .borrow_mut()
            .push(Err(ApiError::RateLimited {
                retry_after: std::time::Duration::from_secs(30),
            }));
        let (download, _calls) = downloader(HashMap::new());
        let ids = vec!["1:2".to_string()];
        let items = scan_and_resolve!(st, Some(&script), &download, &ids, "png", None);
        assert_eq!(items.len(), 1);
        let err = items[0].error.as_deref().unwrap();
        assert!(err.contains("rate limited"), "{err}");
    }

    // ---- NWS-2958: fingerprinted render reuse ----

    /// What a synthetic file's editable parts hold; `Default` is v1.
    #[derive(Clone)]
    struct Design {
        version: &'static str,
        /// Frame A's text (`1:2` characters).
        title: &'static str,
        /// Frame A's text font.
        font: &'static str,
        /// Main component `3:1`'s fill red channel — also resolved into its
        /// instance `4:2`, as the REST response would.
        main_red: f64,
        /// Main component child `3:2`'s text — deliberately *not*
        /// propagated into the instance's expansion, to prove the
        /// main-component dependency alone invalidates.
        main_label: &'static str,
        /// Frame D's child image fill content hash.
        image_ref: &'static str,
        /// Frame E's explicit variable mode, inherited by `6:2`.
        mode: &'static str,
        /// Frame B's name.
        b_name: &'static str,
    }

    impl Default for Design {
        fn default() -> Self {
            Design {
                version: "v1",
                title: "Hello",
                font: "Inter",
                main_red: 0.1,
                main_label: "Go",
                image_ref: "img1",
                mode: "light",
                b_name: "B",
            }
        }
    }

    /// A synthetic `GET /v1/files/:key` response: frames A (text), B,
    /// C (an instance of main component `3:1`), D (an image fill), E
    /// (explicit variable mode) and a masked group.
    fn design_file(d: &Design) -> Value {
        json!({
            "name": "Synthetic",
            "version": d.version,
            "lastModified": "2026-11-01T00:00:00Z",
            "document": {"id": "0:0", "type": "DOCUMENT", "name": "Document", "children": [
                {"id": "0:1", "type": "CANVAS", "name": "Page", "children": [
                    {"id": "1:1", "type": "FRAME", "name": "A", "children": [
                        {"id": "1:2", "type": "TEXT", "name": "Title", "characters": d.title,
                         "style": {"fontFamily": d.font, "fontSize": 16.0}}
                    ]},
                    {"id": "2:1", "type": "FRAME", "name": d.b_name, "children": [
                        {"id": "2:2", "type": "RECTANGLE", "name": "R",
                         "fills": [{"type": "SOLID", "color": {"r": 0.5, "g": 0.5, "b": 0.5, "a": 1.0}}]}
                    ]},
                    {"id": "3:1", "type": "COMPONENT", "name": "Button",
                     "fills": [{"type": "SOLID", "color": {"r": d.main_red, "g": 0.0, "b": 0.0, "a": 1.0}}],
                     "children": [
                        {"id": "3:2", "type": "TEXT", "name": "Label", "characters": d.main_label}
                    ]},
                    {"id": "4:1", "type": "FRAME", "name": "C", "children": [
                        {"id": "4:2", "type": "INSTANCE", "name": "Button", "componentId": "3:1",
                         "fills": [{"type": "SOLID", "color": {"r": d.main_red, "g": 0.0, "b": 0.0, "a": 1.0}}],
                         "children": [
                            {"id": "I4:2;3:2", "type": "TEXT", "name": "Label", "characters": "Go"}
                        ]}
                    ]},
                    {"id": "5:1", "type": "FRAME", "name": "D", "children": [
                        {"id": "5:2", "type": "RECTANGLE", "name": "Photo",
                         "fills": [{"type": "IMAGE", "imageRef": d.image_ref, "scaleMode": "FILL"}]}
                    ]},
                    {"id": "6:1", "type": "FRAME", "name": "E",
                     "explicitVariableModes": {"VariableCollectionId:1:1": d.mode},
                     "children": [
                        {"id": "6:2", "type": "RECTANGLE", "name": "Swatch"}
                    ]},
                    {"id": "7:1", "type": "GROUP", "name": "Masked", "children": [
                        {"id": "7:2", "type": "RECTANGLE", "name": "Mask", "isMask": true},
                        {"id": "7:3", "type": "RECTANGLE", "name": "Clipped"}
                    ]}
                ]}
            ]},
            "components": {"3:1": {"key": "kb", "name": "Button", "description": ""}},
            "componentSets": {},
            "styles": {}
        })
    }

    // The pipeline type is only nameable at an `open_store!` site, so the
    // reads these tests repeat are macros, like `scan_and_resolve!`.

    /// Apply `d` exactly as a pull does: sync, then the version-triggered
    /// eviction of `images` rows (`cli::pull::do_pull`'s own sequence).
    macro_rules! mirror {
        ($st:expr, $d:expr) => {{
            let d: &Design = $d;
            let flattened = crate::flatten::flatten_file(&design_file(d)).unwrap();
            let prior = $st.rtx(|((nodes, ..), components, component_sets, styles, ..)| {
                crate::store::collect_sweepable(&nodes, &components, &component_sets, &styles)
            });
            crate::store::sync(&mut $st, &prior, &flattened, 0);
            let stale = $st.rtx(|(_, _, _, _, _, _, _, cache, _, images, pins, ..)| {
                let mut ids = crate::store::stale_cache_ids(&cache, d.version);
                ids.extend(crate::store::stale_image_ids(&images, &pins, d.version));
                ids
            });
            crate::store::evict_stale_cache(&mut $st, &stale);
        }};
    }

    macro_rules! fp {
        ($st:expr, $id:expr) => {
            fp!($st, $id, "png", 1000)
        };
        ($st:expr, $id:expr, $format:expr, $scale:expr) => {
            $st.rtx(|((nodes, children, ..), ..)| {
                render_fingerprint(&nodes, &children, $id, $format, $scale)
            })
        };
    }

    macro_rules! index_rows {
        ($st:expr) => {
            $st.rtx(|(.., index, _)| {
                index
                    .iter()
                    .map(|(_, row)| row)
                    .collect::<Vec<RenderIndexRec>>()
            })
        };
    }

    macro_rules! blob_keys {
        ($st:expr) => {
            $st.rtx(|(.., blobs)| blobs.iter().map(|(k, _)| k).collect::<Vec<String>>())
        };
    }

    fn reuse() -> RenderPolicy {
        RenderPolicy {
            reuse: true,
            ..RenderPolicy::default()
        }
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Script one `images_render` answer covering `ids`, each node's URL
    /// `https://s3/<id>-<tag>.png`.
    fn answer(script: &Script, ids: &[String], tag: &str) {
        let map: serde_json::Map<String, Value> = ids
            .iter()
            .map(|id| (id.clone(), json!(format!("https://s3/{id}-{tag}.png"))))
            .collect();
        script
            .render_responses
            .borrow_mut()
            .push(Ok(json!({ "images": map })));
    }

    /// A downloader serving 4 bytes (`tag`'s first byte plus the node id's
    /// leading digit) for every URL `answer` builds.
    fn url_bytes(url: &str) -> Result<Vec<u8>, ApiError> {
        let name = url.trim_start_matches("https://s3/");
        let (id, tag) = name
            .trim_end_matches(".png")
            .rsplit_once('-')
            .ok_or_else(|| ApiError::Network(format!("unexpected url {url}")))?;
        Ok(vec![tag.as_bytes()[0], id.as_bytes()[0], b'p', b'g'])
    }

    // -- the fingerprint itself --

    /// The rendering-contract fixtures (NWS-2958 revised: text, instances,
    /// image fills, ancestor effects): each edit changes exactly the
    /// fingerprints of the renders that show it.
    #[test]
    fn a_fingerprint_changes_only_with_its_own_subtree_and_render_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        let v1 = Design::default();
        mirror!(st, &v1);
        let frames = ["1:1", "2:1", "4:1", "5:1", "6:2"];
        let base: Vec<Option<String>> = frames.iter().map(|id| fp!(st, id)).collect();
        assert!(base.iter().all(Option::is_some), "{base:?}");
        let distinct: BTreeSet<_> = base.iter().collect();
        assert_eq!(distinct.len(), frames.len(), "one fingerprint per node");

        // Deterministic, and blind to the version: re-mirroring identical
        // content under a new version keeps every fingerprint.
        mirror!(
            st,
            &Design {
                version: "v2",
                ..v1.clone()
            }
        );
        assert_eq!(
            frames.iter().map(|id| fp!(st, id)).collect::<Vec<_>>(),
            base
        );

        // Render settings are part of it.
        assert_ne!(fp!(st, "1:1", "svg", 1000), base[0]);
        assert_ne!(fp!(st, "1:1", "png", 2000), base[0]);

        // Each edit, and the fingerprints it must change.
        let edits: [(Design, &[&str]); 7] = [
            (
                Design {
                    title: "Hi",
                    ..v1.clone()
                },
                &["1:1"],
            ), // text
            (
                Design {
                    font: "Basis",
                    ..v1.clone()
                },
                &["1:1"],
            ), // font
            (
                Design {
                    b_name: "B2",
                    ..v1.clone()
                },
                &["2:1"],
            ), // own props
            // Main component edit, resolved into the instance (REST).
            (
                Design {
                    main_red: 0.9,
                    ..v1.clone()
                },
                &["4:1"],
            ),
            // Main component edit the expansion doesn't show.
            (
                Design {
                    main_label: "Buy",
                    ..v1.clone()
                },
                &["4:1"],
            ),
            (
                Design {
                    image_ref: "img2",
                    ..v1.clone()
                },
                &["5:1"],
            ), // fill
            (
                Design {
                    mode: "dark",
                    ..v1.clone()
                },
                &["6:2"],
            ), // inherited mode
        ];
        const VERSIONS: [&str; 7] = ["e0", "e1", "e2", "e3", "e4", "e5", "e6"];
        for (n, (design, changed)) in edits.into_iter().enumerate() {
            let version = VERSIONS[n];
            mirror!(st, &Design { version, ..design });
            for (id, before) in frames.iter().zip(&base) {
                let now = fp!(st, id);
                assert!(now.is_some(), "{id} keeps a fingerprint after edit {n}");
                if changed.contains(id) {
                    assert_ne!(&now, before, "edit {n} must change {id}");
                } else {
                    assert_eq!(&now, before, "edit {n} must leave {id} alone");
                }
            }
            mirror!(
                st,
                &Design {
                    version: "back",
                    ..v1.clone()
                }
            );
        }
    }

    /// The conservative fallback: no fingerprint (so per-version caching
    /// only) for a node a sibling mask may clip, or one not mirrored.
    #[test]
    fn a_masked_or_unmirrored_node_has_no_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        mirror!(st, &Design::default());
        assert!(fp!(st, "7:2").is_some(), "the mask itself is fine");
        assert_eq!(fp!(st, "7:3"), None, "drawn after a sibling mask");
        assert_eq!(fp!(st, "99:9"), None, "not in the mirror");
    }

    // -- reuse across versions, through scan + resolve --

    /// Done-when: editing one frame leaves cached renders of unrelated
    /// frames valid (no image request for them), while editing a frame's
    /// own content, or a main component it instances, invalidates it.
    #[test]
    fn with_reuse_an_edit_refetches_only_the_renders_that_show_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        let v1 = Design::default();
        mirror!(st, &v1);
        let script = Script::new();
        let frames = ids(&["1:1", "2:1", "4:1"]);

        answer(&script, &frames, "a");
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &frames, "png", None, reuse());
        assert!(items.iter().all(|i| !i.cached && i.error.is_none()));

        // Edit frame A's text.
        mirror!(
            st,
            &Design {
                version: "v2",
                title: "Edited",
                ..v1.clone()
            }
        );
        answer(&script, &ids(&["1:1"]), "b");
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &frames, "png", None, reuse());
        assert_eq!(script.render_calls.borrow()[1], ids(&["1:1"]));
        assert_eq!(
            script.render_versions.borrow()[1].as_deref(),
            Some("v2"),
            "a refetch is still pinned to the mirrored version"
        );
        let cached: Vec<bool> = items.iter().map(|i| i.cached).collect();
        assert_eq!(cached, [false, true, true]);
        assert_eq!(items[0].bytes[0], b'b');
        assert_eq!(items[1].bytes[0], b'a', "B is served from the v1 render");

        // Edit the main component C instances.
        mirror!(
            st,
            &Design {
                version: "v3",
                title: "Edited",
                main_red: 0.8,
                ..v1.clone()
            }
        );
        answer(&script, &ids(&["4:1"]), "c");
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &frames, "png", None, reuse());
        assert_eq!(script.render_calls.borrow()[2], ids(&["4:1"]));
        let cached: Vec<bool> = items.iter().map(|i| i.cached).collect();
        assert_eq!(cached, [true, true, false]);

        // Nothing left to fetch: even without a token every render hits.
        let items = scan_and_resolve!(st, None, &url_bytes, &frames, "png", None, reuse());
        assert!(items.iter().all(|i| i.cached && i.error.is_none()));
        assert_eq!(script.render_calls.borrow().len(), 3);

        // Orphan cleanup: the superseded A and C renders are gone, along
        // with their blobs; one row and one blob per frame remain.
        let rows = index_rows!(st);
        let subjects: Vec<&str> = rows.iter().map(|r| r.subject.as_str()).collect();
        assert_eq!(rows.len(), 3, "{subjects:?}");
        let live: BTreeSet<String> = rows.iter().map(|r| r.sha256.clone()).collect();
        assert_eq!(blob_keys!(st).into_iter().collect::<BTreeSet<_>>(), live);
        for row in &rows {
            assert_eq!(Some(row.fingerprint.clone()), fp!(st, &row.subject));
        }
    }

    /// The default (no opt-in) behaves exactly as before NWS-2958: any
    /// version change refetches every render, and the fingerprint tables
    /// are never written.
    #[test]
    fn without_reuse_a_version_change_refetches_every_render() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        let v1 = Design::default();
        mirror!(st, &v1);
        let script = Script::new();
        let frames = ids(&["1:1", "2:1", "4:1"]);

        answer(&script, &frames, "a");
        scan_and_resolve!(st, Some(&script), &url_bytes, &frames, "png", None);
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &frames, "png", None);
        assert!(items.iter().all(|i| i.cached), "same version: all hits");

        mirror!(
            st,
            &Design {
                version: "v2",
                title: "Edited",
                ..v1.clone()
            }
        );
        answer(&script, &frames, "b");
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &frames, "png", None);
        assert_eq!(script.render_calls.borrow()[1], frames);
        assert!(items.iter().all(|i| !i.cached));
        assert!(index_rows!(st).is_empty());
        assert!(blob_keys!(st).is_empty());
    }

    #[test]
    fn refresh_refetches_a_valid_fingerprinted_render() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        mirror!(st, &Design::default());
        let script = Script::new();
        let frame = ids(&["2:1"]);
        answer(&script, &frame, "a");
        scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, reuse());
        let first_blob = index_rows!(st)[0].sha256.clone();

        answer(&script, &frame, "b");
        let refresh = RenderPolicy {
            refresh: true,
            ..reuse()
        };
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, refresh);
        assert!(!items[0].cached);
        assert_eq!(items[0].bytes[0], b'b');
        assert_eq!(script.render_calls.borrow().len(), 2);
        // The row now points at the new bytes; the displaced blob is gone.
        let rows = index_rows!(st);
        assert_eq!(rows.len(), 1);
        assert_ne!(rows[0].sha256, first_blob);
        assert_eq!(blob_keys!(st), vec![rows[0].sha256.clone()]);
    }

    /// Switching policies after a refresh must never resurrect either
    /// cache's pre-refresh bytes. Ordinary no-reuse fetches still leave
    /// the fingerprint cache alone.
    #[test]
    fn refresh_supersedes_both_cache_representations_in_both_directions() {
        for initial in [RenderPolicy::default(), reuse()] {
            let dir = tempfile::tempdir().unwrap();
            let mut st = crate::open_store!(dir.path().join("db"));
            mirror!(st, &Design::default());
            let script = Script::new();
            let frame = ids(&["2:1"]);
            answer(&script, &frame, "a");
            scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, initial);

            let refresh = RenderPolicy {
                reuse: !initial.reuse,
                refresh: true,
                ..RenderPolicy::default()
            };
            answer(&script, &frame, "b");
            let fresh =
                scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, refresh);
            assert_eq!(fresh[0].bytes[0], b'b');
            for policy in [initial, refresh, initial] {
                let policy = RenderPolicy {
                    refresh: false,
                    ..policy
                };
                let hit = scan_and_resolve!(st, None, &url_bytes, &frame, "png", None, policy);
                assert!(hit[0].cached, "{initial:?} -> {refresh:?}: {hit:?}");
                assert_eq!(hit[0].bytes, fresh[0].bytes);
            }
            assert_eq!(script.render_calls.borrow().len(), 2);
            if !refresh.reuse {
                assert!(index_rows!(st).is_empty());
                assert!(blob_keys!(st).is_empty());
            }
        }
    }

    #[test]
    fn interrupted_refresh_commits_each_completed_render_and_its_blob_cleanup() {
        for reuse in [false, true] {
            for shared_blob in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let db = dir.path().join("db");
                let mut st = crate::open_store!(&db);
                mirror!(st, &Design::default());
                let script = Script::new();
                let frames = ids(&["1:1", "2:1"]);

                // Seed both cache representations so each policy has old bytes.
                let seed = RenderPolicy {
                    reuse: true,
                    refresh: true,
                    ..RenderPolicy::default()
                };
                let old_download = |url: &str| {
                    if shared_blob {
                        Ok(b"shared".to_vec())
                    } else {
                        url_bytes(url)
                    }
                };
                answer(&script, &frames, "a");
                let old =
                    scan_and_resolve!(st, Some(&script), &old_download, &frames, "png", None, seed);
                assert!(old.iter().all(|item| item.error.is_none()));
                assert_eq!(index_rows!(st).len(), 2);

                let refresh = RenderPolicy { reuse, ..seed };
                let interrupt = |url: &str| {
                    if url == "https://s3/2:1-b.png" {
                        panic!("second render interrupted");
                    }
                    url_bytes(url)
                };
                answer(&script, &frames, "b");
                let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    scan_and_resolve!(st, Some(&script), &interrupt, &frames, "png", None, refresh)
                }))
                .unwrap_err();
                assert_eq!(
                    panic.downcast_ref::<&str>(),
                    Some(&"second render interrupted")
                );
                drop(st);

                let mut st = crate::open_store!(&db);
                let fresh = url_bytes("https://s3/1:1-b.png").unwrap();
                for reuse in [false, true] {
                    let policy = RenderPolicy {
                        reuse,
                        ..RenderPolicy::default()
                    };
                    let hits =
                        scan_and_resolve!(st, None, &url_bytes, &frames, "png", None, policy);
                    assert!(hits.iter().all(|item| item.cached && item.error.is_none()));
                    assert_eq!(hits[0].bytes, fresh, "{refresh:?} -> {policy:?}");
                    assert_eq!(hits[1].bytes, old[1].bytes);
                }
                let mut expected_blobs = vec![render_blob_digest(&old[1].bytes)];
                if reuse {
                    expected_blobs.push(render_blob_digest(&fresh));
                }
                expected_blobs.sort();
                assert_eq!(blob_keys!(st), expected_blobs);
            }
        }
    }

    #[test]
    fn missing_version_disables_fingerprint_reads_and_preserves_existing_rows() {
        for missing_meta in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut st = crate::open_store!(dir.path().join("db"));
            mirror!(st, &Design::default());
            let script = Script::new();
            let frame = ids(&["2:1"]);
            answer(&script, &frame, "a");
            scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, reuse());
            let before = index_rows!(st);
            if missing_meta {
                st.wtx(|tx| tx.remove(&Id::Meta));
            } else {
                mirror!(
                    st,
                    &Design {
                        version: "",
                        ..Design::default()
                    }
                );
            }

            // Matching nodes and intact fingerprinted bytes are still a
            // miss without a mirrored version to pin their provenance.
            let miss = scan_and_resolve!(st, None, &url_bytes, &frame, "png", None, reuse());
            assert!(!miss[0].cached);
            assert!(miss[0].error.is_some());
            answer(&script, &frame, "b");
            let fetched =
                scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, reuse());
            assert!(!fetched[0].cached);
            assert_eq!(fetched[0].bytes[0], b'b');
            assert_eq!(script.render_versions.borrow()[1], None);
            assert_eq!(index_rows!(st), before);
            assert_eq!(blob_keys!(st), vec![before[0].sha256.clone()]);
        }
    }

    /// Count actual fingerprinted subjects and decoded sibling prefixes,
    /// rather than using timing thresholds. Growing unrelated cached
    /// content must not grow the work of a repeated first-frame hit.
    #[test]
    fn repeated_hits_skip_whole_cache_maintenance_and_sibling_parsing_is_linear() {
        for count in [16, 256] {
            let dir = tempfile::tempdir().unwrap();
            let mut st = crate::open_store!(dir.path().join("db"));
            let frames: Vec<String> = (0..count).map(|n| format!("1:{n}")).collect();
            let children: Vec<Value> = frames
                .iter()
                .map(|id| json!({"id": id, "type": "FRAME", "name": id}))
                .collect();
            let file = json!({
                "name": "Synthetic", "version": "v1", "lastModified": "synthetic",
                "document": {"id": "0:0", "type": "DOCUMENT", "children": [
                    {"id": "0:1", "type": "CANVAS", "children": children}
                ]}
            });
            let flattened = crate::flatten::flatten_file(&file).unwrap();
            crate::store::sync(&mut st, &Default::default(), &flattened, 0);
            let scanned = st.rtx(|readers| {
                crate::with_scan_readers!(readers, |r| {
                    scan_split(&r, &frames, &[], "png", 1000, reuse())
                })
            });
            assert_eq!(scanned.misses.fingerprint_work, (count, count - 1));
            let script = Script::new();
            answer(&script, &frames, "a");
            resolve(
                &mut st,
                scanned,
                Some(&script),
                &url_bytes,
                Some("file"),
                &frames,
                "png",
                None,
            );

            // Make every stored row's provenance older than the mirror,
            // so an accidental maintenance pass must compute them all.
            let mut meta = st.rtx(|(_, _, _, _, _, _, meta, ..)| meta.get(&0).unwrap());
            meta.version = "v2".to_string();
            st.wtx(|tx| tx.upsert(&Id::Meta, &Rec::Meta(meta.clone())));
            for _ in 0..3 {
                let hit = st.rtx(|readers| {
                    crate::with_scan_readers!(readers, |r| {
                        scan_split(&r, &frames[..1], &[], "png", 1000, reuse())
                    })
                });
                assert_eq!(hit.misses.fingerprint_work, (1, 0), "{count} cached frames");
                assert_eq!(hit.render_hits.len(), 1);
                assert!(hit.misses.render_index.is_empty());
                assert!(hit.misses.orphans.is_empty());
                let fills_only = st.rtx(|readers| {
                    crate::with_scan_readers!(readers, |r| {
                        scan_split(&r, &[], &frames[..1], "png", 1000, reuse())
                    })
                });
                assert_eq!(fills_only.misses.fingerprint_work, (0, 0));
                assert!(fills_only.misses.render_index.is_empty());
            }
        }
    }

    #[test]
    fn a_render_miss_memoizes_only_one_digest_per_indexed_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        let frames: Vec<String> = (0..24).map(|n| format!("1:{n}")).collect();
        let mut child =
            json!({"id": "2:0", "type": "RECTANGLE", "syntheticPayload": "x".repeat(16_384)});
        for id in frames.iter().rev() {
            child = json!({"id": id, "type": "FRAME", "children": [child]});
        }
        let file = json!({
            "name": "Synthetic", "version": "v1", "lastModified": "synthetic",
            "document": {"id": "0:0", "type": "DOCUMENT", "children": [
                {"id": "0:1", "type": "CANVAS", "children": [child]}
            ]}
        });
        let flattened = crate::flatten::flatten_file(&file).unwrap();
        crate::store::sync(&mut st, &Default::default(), &flattened, 0);
        let script = Script::new();
        answer(&script, &frames, "a");
        let seeded =
            scan_and_resolve!(st, Some(&script), &url_bytes, &frames, "png", None, reuse());
        assert!(seeded.iter().all(|item| item.error.is_none()));

        // A single uncached render makes scan check all indexed ancestors.
        let miss = st.rtx(|readers| {
            crate::with_scan_readers!(readers, |r| {
                scan_split(&r, &ids(&["2:0"]), &[], "png", 1000, reuse())
            })
        });
        assert_eq!(miss.misses.render_index.len(), frames.len());
        assert_eq!(miss.misses.fingerprint_work.0, frames.len() + 1);
        assert!(miss.misses.orphans.is_empty());
        assert_eq!(
            miss.misses.fingerprint_memo_bytes,
            (frames.len() + 1) * SHA256_OUTPUT_LEN
        );
    }

    #[test]
    fn previous_fingerprint_scheme_is_refetched_and_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        mirror!(st, &Design::default());
        let script = Script::new();
        let frame = ids(&["2:1"]);
        answer(&script, &frame, "a");
        scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, reuse());
        let mut old = index_rows!(st).pop().unwrap();
        let current_key = Id::RenderIndex(old.fingerprint);
        old.fingerprint = "previous-fingerprint".to_string();
        old.scheme = 1;
        st.wtx(|tx| {
            tx.remove(&current_key);
            tx.upsert(
                &Id::RenderIndex(old.fingerprint.clone()),
                &Rec::RenderIndex(old.clone()),
            );
        });

        answer(&script, &frame, "b");
        let fresh = scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, reuse());
        assert!(!fresh[0].cached);
        assert_eq!(fresh[0].bytes[0], b'b');
        let records = index_rows!(st);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].scheme, RENDER_FINGERPRINT_SCHEME);
        assert_eq!(blob_keys!(st), [records[0].sha256.clone()]);
    }

    /// Blobs are validated by digest on read: bytes that no longer hash
    /// to their key are never served.
    #[test]
    fn a_corrupted_render_blob_is_a_miss_and_is_refetched() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        mirror!(st, &Design::default());
        let script = Script::new();
        let frame = ids(&["2:1"]);
        answer(&script, &frame, "a");
        let first = scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, reuse());
        let sha = index_rows!(st)[0].sha256.clone();
        st.wtx(|tx| {
            tx.upsert(
                &Id::RenderBlob(sha.clone()),
                &Rec::RenderBlob(RenderBlobRec {
                    sha256: sha.clone(),
                    bytes: vec![0xde, 0xad, 0xbe, 0xef],
                }),
            );
        });

        answer(&script, &frame, "a");
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &frame, "png", None, reuse());
        assert!(!items[0].cached, "a tampered blob must read as a miss");
        assert_eq!(items[0].bytes, first[0].bytes);
        assert_eq!(script.render_calls.borrow().len(), 2);
        // Refetching the same bytes repaired the blob under its key.
        let items = scan_and_resolve!(st, None, &url_bytes, &frame, "png", None, reuse());
        assert!(items[0].cached);
        assert_eq!(items[0].bytes, first[0].bytes);
    }

    /// The hard byte quota evicts still-valid renders, oldest first.
    #[test]
    fn the_byte_quota_evicts_the_oldest_renders_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::open_store!(dir.path().join("db"));
        mirror!(st, &Design::default());
        let script = Script::new();
        // Every render is 4 bytes: room for two.
        let policy = RenderPolicy {
            max_bytes: 8,
            ..reuse()
        };
        for id in ["1:1", "2:1", "4:1"] {
            answer(&script, &ids(&[id]), "a");
            scan_and_resolve!(
                st,
                Some(&script),
                &url_bytes,
                &ids(&[id]),
                "png",
                None,
                policy
            );
        }
        let mut subjects: Vec<String> = index_rows!(st).into_iter().map(|r| r.subject).collect();
        subjects.sort();
        assert_eq!(subjects, ids(&["2:1", "4:1"]), "1:1 was oldest");
        assert_eq!(blob_keys!(st).len(), 2);

        // The evicted render is fetched again; the others still hit.
        answer(&script, &ids(&["1:1"]), "a");
        let all = ids(&["1:1", "2:1", "4:1"]);
        let items = scan_and_resolve!(st, Some(&script), &url_bytes, &all, "png", None, policy);
        assert_eq!(script.render_calls.borrow()[3], ids(&["1:1"]));
        let cached: Vec<bool> = items.iter().map(|i| i.cached).collect();
        assert_eq!(cached, [false, true, true]);
        let mut subjects: Vec<String> = index_rows!(st).into_iter().map(|r| r.subject).collect();
        subjects.sort();
        assert_eq!(subjects, ids(&["1:1", "4:1"]), "now 2:1 was oldest");
    }

    #[test]
    fn interrupted_batch_leaves_the_render_cache_within_quota() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let mut st = crate::open_store!(&db);
        mirror!(st, &Design::default());
        let script = Script::new();
        let policy = RenderPolicy {
            max_bytes: 4,
            ..reuse()
        };
        let old = ids(&["1:1"]);
        answer(&script, &old, "a");
        let seed = scan_and_resolve!(st, Some(&script), &url_bytes, &old, "png", None, policy);
        assert!(seed[0].error.is_none());

        let frames = ids(&["2:1", "4:1"]);
        let interrupt = |url: &str| {
            if url == "https://s3/4:1-b.png" {
                panic!("second render interrupted");
            }
            url_bytes(url)
        };
        answer(&script, &frames, "b");
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scan_and_resolve!(st, Some(&script), &interrupt, &frames, "png", None, policy)
        }))
        .unwrap_err();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"second render interrupted")
        );
        drop(st);

        let mut st = crate::open_store!(&db);
        let items = scan_and_resolve!(st, None, &url_bytes, &frames[..1], "png", None, policy);
        assert!(items[0].cached);
        assert_eq!(blob_keys!(st), [render_blob_digest(&items[0].bytes)]);
        let rows = index_rows!(st);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject, "2:1");
    }

    // -- eviction planning --

    fn row(fp: &str, seq: u64, sha: &str, len: u64) -> (String, RenderIndexRec) {
        (
            fp.to_string(),
            RenderIndexRec {
                fingerprint: fp.to_string(),
                scheme: RENDER_FINGERPRINT_SCHEME,
                subject: "1:1".to_string(),
                format: "png".to_string(),
                scale_milli: 1000,
                file_version: "v1".to_string(),
                seq,
                sha256: sha.to_string(),
                byte_len: len,
            },
        )
    }

    #[test]
    fn eviction_drops_orphans_oldest_first_then_enforces_the_quota_oldest_first() {
        let index: BTreeMap<String, RenderIndexRec> = [
            row("f-new-orphan", 5, "s1", 10),
            row("f-old-orphan", 1, "s2", 10),
            row("f-valid-old", 2, "s3", 10),
            row("f-valid-mid", 3, "s4", 10),
            row("f-valid-new", 4, "s5", 10),
        ]
        .into_iter()
        .collect();
        let orphans: BTreeSet<String> = ["f-new-orphan", "f-old-orphan"].map(String::from).into();

        // Plenty of room: only orphans go.
        let plan = plan_render_eviction(&index, &orphans, 1_000);
        assert_eq!(plan.index, ["f-old-orphan", "f-new-orphan"]);
        assert_eq!(plan.blobs, ["s1", "s2"]);

        // Room for two: then the oldest valid render goes too.
        let plan = plan_render_eviction(&index, &orphans, 20);
        assert_eq!(plan.index, ["f-old-orphan", "f-new-orphan", "f-valid-old"]);
        assert_eq!(plan.blobs, ["s1", "s2", "s3"]);

        // A zero quota empties the cache, deterministically ordered.
        let plan = plan_render_eviction(&index, &BTreeSet::new(), 0);
        assert_eq!(
            plan.index,
            [
                "f-old-orphan",
                "f-valid-old",
                "f-valid-mid",
                "f-valid-new",
                "f-new-orphan"
            ]
        );
    }

    #[test]
    fn eviction_ties_break_by_fingerprint_and_shared_blobs_count_once() {
        let index: BTreeMap<String, RenderIndexRec> = [
            row("b", 1, "shared", 10),
            row("a", 1, "shared", 10),
            row("c", 2, "own", 10),
        ]
        .into_iter()
        .collect();
        let none = BTreeSet::new();
        // 20 distinct bytes fit exactly: nothing to do.
        let plan = plan_render_eviction(&index, &none, 20);
        assert_eq!(plan, RenderEviction::default());

        // Over by one: "a" (tie at seq 1, smaller fingerprint) goes first,
        // but its blob stays while "b" still references it, so "b" goes
        // too before the total drops.
        let plan = plan_render_eviction(&index, &none, 19);
        assert_eq!(plan.index, ["a", "b"]);
        assert_eq!(plan.blobs, ["shared"]);
    }
}
