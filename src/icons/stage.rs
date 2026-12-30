//! Images made ready for kitty (fitted to their cells, then handed over:
//! see `ui::kitty::stage`), kept by item. While the view scrolls this is
//! done on the worker pool, and an item shows a frame later, instead of
//! holding up the frame that scrolled it in.

use std::{
    collections::HashSet,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
};

use lru::LruCache;
use ratatui_image::FontSize;

use super::{Fit, dim_image, fit_to_font};
use crate::ui::kitty::{self, Staged};

/// Item, its box in cells, drawn faded.
pub type Key = (PathBuf, u16, u16, bool);

pub enum Look<'a> {
    Ready(&'a mut Staged),
    /// Being made ready: shows next frame.
    Coming,
    /// No image loaded for the item.
    Missing,
}

pub struct Stage {
    ready: LruCache<Key, Staged>,
    pending: HashSet<Key>,
    tx: mpsc::Sender<(Key, Staged)>,
    rx: mpsc::Receiver<(Key, Staged)>,
}

impl Stage {
    pub fn new(keep: usize) -> Self {
        let (tx, rx) = mpsc::channel();
        Self { ready: LruCache::new(NonZeroUsize::new(keep.max(1)).unwrap()), pending: HashSet::new(), tx, rx }
    }

    fn drain(&mut self) {
        while let Ok((key, staged)) = self.rx.try_recv() {
            // Not wanted any more (invalidated meanwhile): dropped
            if self.pending.remove(&key) {
                self.ready.put(key, staged);
            }
        }
    }

    /// The item's image, ready for kitty. Not ready yet, it's made so from
    /// `source`'s image: at once, or with `later` on the worker pool.
    pub fn get(
        &mut self,
        key: Key,
        later: bool,
        font: FontSize,
        fit: Fit,
        source: impl FnOnce() -> Option<Arc<image::DynamicImage>>,
    ) -> Look<'_> {
        self.drain();
        if !self.ready.contains(&key) {
            if self.pending.contains(&key) {
                return Look::Coming;
            }
            let Some(img) = source() else { return Look::Missing; };
            let (cols, rows, dim) = (key.1, key.2, key.3);
            let make = move || {
                let mut fitted = fit_to_font(&img, font, cols, rows, None, fit);
                if dim {
                    dim_image(&mut fitted, None);
                }
                kitty::stage(&fitted.into_rgba8())
            };
            if later {
                self.pending.insert(key.clone());
                let tx = self.tx.clone();
                rayon::spawn(move || {
                    let _ = tx.send((key, make()));
                });
                return Look::Coming;
            }
            self.ready.put(key.clone(), make());
        }
        match self.ready.get_mut(&key) {
            Some(staged) => Look::Ready(staged),
            None => Look::Missing,
        }
    }

    /// Whether images are being made ready (frames keep coming for them).
    pub fn busy(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn invalidate(&mut self, path: &Path) {
        let keys: Vec<Key> = self.ready.iter().filter(|(k, _)| k.0 == path).map(|(k, _)| k.clone()).collect();
        for k in keys {
            self.ready.pop(&k);
        }
        self.pending.retain(|k| k.0 != path);
    }

    pub fn clear(&mut self) {
        self.ready.clear();
        self.pending.clear();
    }
}
