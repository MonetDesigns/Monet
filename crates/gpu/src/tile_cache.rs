//! LRU cache for rendered, document-anchored tiles.
//!
//! The key deliberately ignores the tile's target `x`/`y`: those move when the viewport pans, while
//! the document tile does not. A hit is copied at its new target position. Only complete tiles are
//! cached; an edge tile is a crop whose content changes with the viewport, so it is always drawn.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use figcraft_doc::Document;
use figcraft_pipeline::TileKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    document: u64,
    revision: u64,
    page: u64,
    scope: u64,
    doc_x: i32,
    doc_y: i32,
    side: u32,
    scale: u64,
    quality: u8,
    materials: u8,
    bleed: u32,
}

impl Key {
    fn of(tile: &TileKey, bleed: u32, document: &Arc<Document>) -> Self {
        Self {
            document: Arc::as_ptr(document) as usize as u64,
            revision: tile.revision,
            page: tile.page.0,
            scope: tile.scope,
            doc_x: tile.doc_x,
            doc_y: tile.doc_y,
            side: tile.side,
            scale: tile.scale,
            quality: tile.quality,
            materials: tile.materials,
            bleed,
        }
    }
}

#[derive(Clone)]
struct Entry {
    pixels: Vec<u8>,
    last_used: u64,
    /// Identity guard: a new `Document` can land at the same address as a closed one, and every
    /// document starts at revision 0, so the pointer key alone is not enough.
    document: Weak<Document>,
}

/// A small LRU. One 512² RGBA tile is 1 MiB; the default 32-tile budget is 32 MiB, enough for two
/// 1600×1400 viewports at 512 px tiles (12 tiles each) without growing with the document.
pub struct TileCache {
    capacity: usize,
    tick: u64,
    entries: HashMap<Key, Entry>,
}

impl TileCache {
    pub fn new(capacity: usize) -> Self {
        Self { capacity: capacity.max(1), tick: 0, entries: HashMap::new() }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// A complete tile only. Partial edge tiles are intentionally not cached.
    pub fn get(&mut self, tile: &TileKey, bleed: u32, document: &Arc<Document>) -> Option<Vec<u8>> {
        if !tile.is_full() {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        let key = Key::of(tile, bleed, document);
        let entry = self.entries.get_mut(&key)?;
        if !std::ptr::eq(entry.document.as_ptr(), Arc::as_ptr(document)) {
            return None;
        }
        entry.last_used = self.tick;
        Some(entry.pixels.clone())
    }

    pub fn insert(&mut self, tile: &TileKey, bleed: u32, document: &Arc<Document>, pixels: Vec<u8>) {
        if !tile.is_full() || pixels.len() != (tile.side as usize) * (tile.side as usize) * 4 {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let key = Key::of(tile, bleed, document);
        self.entries.insert(key, Entry { pixels, last_used: self.tick, document: Arc::downgrade(document) });
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, entry)| entry.last_used).map(|(key, _)| *key) else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use figcraft_doc::{Document, NodeId};
    use figcraft_pipeline::TileKey;

    use super::TileCache;

    fn doc() -> Arc<Document> {
        Arc::new(Document::new("cache"))
    }

    fn key(doc_x: i32, x: u32, revision: u64) -> TileKey {
        TileKey {
            revision,
            page: NodeId(1),
            scope: 7,
            x,
            y: 0,
            side: 512,
            clip_w: 512,
            clip_h: 512,
            doc_x,
            doc_y: 0,
            scale: 1.0f64.to_bits(),
            quality: 0,
            materials: 1,
        }
    }

    fn pixels() -> Vec<u8> {
        vec![7u8; 512 * 512 * 4]
    }

    #[test]
    fn a_pan_reuses_the_same_document_tile_at_a_new_target() {
        let mut cache = TileCache::new(4);
        let doc = doc();
        cache.insert(&key(0, 0, 1), 32, &doc, pixels());
        let hit = cache.get(&key(0, 512, 1), 32, &doc).expect("the document tile is the same");
        assert_eq!(hit, pixels());
    }

    #[test]
    fn a_revision_or_scale_change_misses() {
        let mut cache = TileCache::new(4);
        let doc = doc();
        cache.insert(&key(0, 0, 1), 32, &doc, pixels());
        assert!(cache.get(&key(0, 0, 2), 32, &doc).is_none());
        let mut scaled = key(0, 0, 1);
        scaled.scale = 2.0f64.to_bits();
        assert!(cache.get(&scaled, 32, &doc).is_none());
    }

    #[test]
    fn another_document_never_hits() {
        let mut cache = TileCache::new(4);
        cache.insert(&key(0, 0, 1), 32, &doc(), pixels());
        assert!(cache.get(&key(0, 0, 1), 32, &doc()).is_none());
    }

    #[test]
    fn an_edge_tile_is_never_cached() {
        let mut cache = TileCache::new(4);
        let doc = doc();
        let mut edge = key(0, 0, 1);
        edge.clip_w = 300;
        cache.insert(&edge, 32, &doc, vec![1u8; 300 * 512 * 4]);
        assert!(cache.get(&edge, 32, &doc).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn lru_evicts_the_oldest_entry() {
        let mut cache = TileCache::new(2);
        let doc = doc();
        cache.insert(&key(0, 0, 1), 32, &doc, pixels());
        cache.insert(&key(1, 0, 1), 32, &doc, pixels());
        let _ = cache.get(&key(0, 0, 1), 32, &doc);
        cache.insert(&key(2, 0, 1), 32, &doc, pixels());
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key(1, 0, 1), 32, &doc).is_none(), "the untouched middle entry is the LRU");
        assert!(cache.get(&key(0, 0, 1), 32, &doc).is_some());
    }
}
