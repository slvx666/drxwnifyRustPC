//! Finished cover pictures (corners baked in) on the UI thread, bounded by bytes.
//!
//! Before, every row asked for its cover again each time Slint read the row, and every answer was a fresh copy of
//! the pixels from the core's cache: the same cover lived in memory several times and the heap kept growing with
//! scrolling. Now the core hands a decoded cover over once (`App::take_image`), the finished `slint::Image` is kept
//! here and shared by every row that shows it (cloning an image is a reference count).

use drx_app::App;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

/// Bytes of pixels kept here. Rows hold their pictures while they are on screen, so this is about what comes back
/// when scrolling or returning to a page.
const LIMIT: usize = 10 << 20;

// Bound metadata too, even for tiny covers.
const MAX_ENTRIES: usize = 4096;
type Variant = (u32, u32);

struct Entry {
    variant: Variant,
    image: slint::Image,
    bytes: usize,
    stamp: u64,
}

#[derive(Default)]
struct Cache {
    // Usually one variant per URL. Borrow the URL on every hit and readiness probe.
    map: HashMap<Rc<str>, Vec<Entry>>,
    order: BTreeMap<u64, (Rc<str>, Variant)>,
    clock: u64,
    bytes: usize,
}

impl Cache {
    fn hit(&mut self, url: &str, variant: Variant) -> Option<slint::Image> {
        let entry = self
            .map
            .get_mut(url)?
            .iter_mut()
            .find(|e| e.variant == variant)?;
        if entry.stamp != self.clock {
            let key = self.order.remove(&entry.stamp).expect("indexed cover");
            self.clock += 1;
            entry.stamp = self.clock;
            self.order.insert(self.clock, key);
        }
        Some(entry.image.clone())
    }

    fn insert(&mut self, url: &str, variant: Variant, image: slint::Image, bytes: usize) {
        if bytes > LIMIT || self.hit(url, variant).is_some() {
            return;
        }
        let url = self
            .map
            .get_key_value(url)
            .map(|(key, _)| key.clone())
            .unwrap_or_else(|| Rc::from(url));
        self.clock += 1;
        self.map.entry(url.clone()).or_default().push(Entry {
            variant,
            image,
            bytes,
            stamp: self.clock,
        });
        self.order.insert(self.clock, (url, variant));
        self.bytes += bytes;
        while self.bytes > LIMIT || self.order.len() > MAX_ENTRIES {
            let (_, (url, variant)) = self.order.pop_first().expect("nonempty cache");
            let entries = self.map.get_mut(&url).expect("indexed URL");
            let index = entries
                .iter()
                .position(|e| e.variant == variant)
                .expect("indexed variant");
            self.bytes -= entries.swap_remove(index).bytes;
            if entries.is_empty() {
                self.map.remove(&url);
            }
        }
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

/// The cover at `size` px with `radius` px corners; None (and a load started) when it is not decoded yet.
pub fn get(
    app: &App,
    url: &str,
    size: u32,
    radius: f32,
    round: impl FnOnce(&mut [slint::Rgba8Pixel], usize, f32),
) -> Option<slint::Image> {
    let radius = if radius >= 0.5 {
        radius.min(size as f32 / 2.0)
    } else {
        0.0
    };
    let variant = (size, radius.to_bits());
    let hit = CACHE.with(|c| c.borrow_mut().hit(url, variant));
    if hit.is_some() {
        return hit;
    }
    let Some(p) = app.take_image(url, size) else {
        app.request_image(url, size);
        return None;
    };
    let mut buf =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&p.rgba, p.size, p.size);
    if radius > 0.0 {
        round(
            buf.make_mut_slice(),
            p.size as usize,
            radius.min(p.size as f32 / 2.0),
        );
    }
    let bytes = p.rgba.len();
    drop(p);
    let img = slint::Image::from_rgba8(buf);
    CACHE.with(|c| c.borrow_mut().insert(url, variant, img.clone(), bytes));
    Some(img)
}

/// Whether the cover is ready to show at `size` (in any corner radius, or waiting in the core).
pub fn ready(app: &App, url: &str, size: u32) -> bool {
    CACHE.with(|c| {
        c.borrow()
            .map
            .get(url)
            .is_some_and(|entries| entries.iter().any(|e| e.variant.0 == size))
    }) || app.image(url, size).is_some()
}

/// What is kept now: (pictures, bytes) — for the developer log.
pub fn stats() -> (usize, usize) {
    CACHE.with(|c| {
        let c = c.borrow();
        (c.order.len(), c.bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_preserves_recent_radius_and_accounts_for_variants() {
        let mut cache = Cache::default();
        for radius in [0, 1] {
            cache.insert("a", (32, radius), Default::default(), LIMIT / 2);
        }
        assert!(cache.hit("a", (32, 0)).is_some());
        cache.insert("b", (32, 0), Default::default(), LIMIT / 2);
        assert!(cache.hit("a", (32, 1)).is_none());
        assert!(cache.hit("a", (32, 0)).is_some());
        assert_eq!(cache.bytes, LIMIT);
        assert_eq!(cache.order.len(), 2);
    }
}
