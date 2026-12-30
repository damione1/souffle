use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// One of a few places, freed once every clone is dropped.
#[derive(Clone)]
pub(crate) struct Place(#[expect(dead_code, reason = "held for its drop")] Arc<Taken>);

struct Taken(&'static AtomicUsize);

impl Place {
    pub fn take(taken: &'static AtomicUsize, places: usize) -> Option<Self> {
        let already_taken = taken.fetch_add(1, Ordering::AcqRel);
        // Counted either way: a refused one is dropped here.
        let place = Taken(taken);
        (already_taken < places).then(|| Self(Arc::new(place)))
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
